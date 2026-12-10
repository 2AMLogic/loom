//! Client-issued confirmations of an operator-decision review (#15384).
//!
//! [`super::resolve::require_attended`] stays the default: an operator
//! resolution is recorded only where the operator types the choice at a
//! terminal. An attended chat session — the operator and an agent in one
//! client — has no terminal for the agent's shell, so every `resolve` from it
//! exited [`super::resolve::UNATTENDED`] and the operator approved again from
//! a second window. The operator's ruling on #15384 accepts a confirmation
//! issued by a **trusted client** in place of the typed one, on one condition:
//! the client must show the exact review and attest to a deliberate human
//! response outside the calling agent's control. This module is the daemon's
//! half of that contract; the client that signs is a separate slice.
//!
//! # The exchange
//!
//! 1. `resolve --prepare` reviews the slate (the review the terminal path
//!    prints), binds it into a canonical [`Slate`] document with a one-time
//!    nonce, remembers `nonce → slate digest` in a host [`NonceStore`], and
//!    prints the document. Nothing is recorded and no terminal is needed: the
//!    run is read-only apart from the nonce.
//! 2. The trusted client shows the operator the review and, on the operator's
//!    deliberate approval, writes an [`Attestation`]: the document verbatim
//!    under a marker line carrying an Ed25519 signature by the client's key.
//! 3. `resolve --confirmation FILE` checks the attestation against the public
//!    key named in config ([`KEY_CONFIG_PATH`]), takes the nonce (issued,
//!    unused, unexpired, bound to this exact slate), and only then re-reviews
//!    every item and records through the same re-read, verify and release
//!    steps as the terminal path.
//!
//! # What the signature does and does not prove
//!
//! The daemon holds only a public key, so the calling agent cannot mint a
//! confirmation: the signing key never enters its reach. The nonce store is the
//! daemon user's own state; an actor who can rewrite it can replay an
//! attestation, so the store gives one-time use, not tamper evidence. The
//! residual limit is the key holder, not a forge account: whatever holds the
//! signing key **is** the trusted party, and the daemon cannot tell a
//! deliberate human response from a client that signs without asking. Naming a
//! key is a statement about the client, never to be made on the strength of
//! agent-session output.

use super::resolution::{id_is_markable, Effect};
use crate::config_resolver::get_path;
use crate::fs_util::{write_atomic, AtomicOpts, FileLock};
use ed25519_dalek::{Signature, Verifier as _, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Config path of the trusted client key: an object with `id` and `publicKey`
/// (`ed25519:` plus 64 hex characters). Absent or malformed means no client is
/// trusted and `--confirmation` is refused.
pub const KEY_CONFIG_PATH: &str = "operatorDecision.trustedClientKey";
/// The one key encoding this module reads.
pub const ED25519_PREFIX: &str = "ed25519:";
/// First line of a canonical slate document.
pub const SLATE_HEAD: &str = "loom-operator-slate v=1";
/// Last line of a canonical slate document.
pub const SLATE_TAIL: &str = "end";
/// `--prepare` prints this line, then [`SLATE_BEGIN`], the document, and
/// [`SLATE_END`]; a client takes the lines between the delimiters verbatim.
pub const PREPARED: &str = "PREPARE=true";
/// Opening delimiter of the slate block in `--prepare` output.
pub const SLATE_BEGIN: &str = "# --- BEGIN OPERATOR-DECISION SLATE ---";
/// Closing delimiter of the slate block in `--prepare` output.
pub const SLATE_END: &str = "# --- END OPERATOR-DECISION SLATE ---";
/// The anchored start of an attestation file.
pub const ATTESTATION_MARKER: &str = "<!-- loom:operator-attestation";
/// Domain separation: every signed message starts with these bytes.
const SIGNED_PREFIX: &[u8] = b"loom-operator-attestation-v1\n";
/// The only response an attestation may carry: the operator's own.
pub const RESPONSE_OPERATOR: &str = "operator";
/// How long a prepared slate stays confirmable, in seconds.
pub const TTL_SECS: u64 = 1800;
/// Directory under the loom dir holding the nonce ledger and its lock.
const STORE_DIR: &str = "operator-decision-attestations";

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Unix time now; `0` if the clock is before the epoch.
#[must_use]
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn nonce_bytes() -> [u8; 32] {
    // Two v4 UUIDs carry 244 random bits from the OS CSPRNG (`uuid`'s only
    // randomness source): far past what a one-time, expiring nonce needs, and
    // no second randomness dependency.
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(&uuid::Uuid::new_v4().into_bytes());
    bytes[16..].copy_from_slice(&uuid::Uuid::new_v4().into_bytes());
    bytes
}

/// One reviewed item exactly as the slate binds it: what the resolution
/// record will carry, minus the slate-wide effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlateItem {
    /// Lower-case `owner/repo`.
    pub repo: String,
    /// How the repo was selected at preparation. Legacy slates omit this.
    pub repo_explicit: Option<bool>,
    pub issue: u64,
    pub option: String,
    /// Decision digest.
    pub decision: String,
    /// Option digest of the approved option.
    pub option_digest: String,
    /// Scope digest.
    pub scope: String,
}

/// The canonical document a trusted client shows the operator and signs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slate {
    /// 64 hex characters, issued once by [`NonceStore::issue`].
    pub nonce: String,
    pub effect: Effect,
    pub release: bool,
    pub items: Vec<SlateItem>,
}

fn field<'a>(lines: &mut std::str::Lines<'a>, key: &str) -> Result<String, String> {
    let line = lines
        .next()
        .ok_or_else(|| format!("slate: `{key}=` line missing"))?;
    line.strip_prefix(key)
        .and_then(|rest| rest.strip_prefix('='))
        .map(str::to_string)
        .ok_or_else(|| format!("slate: expected `{key}=`, got `{line}`"))
}

fn digest_field(lines: &mut std::str::Lines<'_>, key: &str) -> Result<String, String> {
    let v = field(lines, key)?;
    if is_hex64(&v) {
        Ok(v)
    } else {
        Err(format!("slate: `{key}=` is not a lowercase sha256"))
    }
}

impl Slate {
    /// The signed document: every line `\n`-terminated except the last, so a
    /// client that drops or keeps the final newline signs the same bytes.
    #[must_use]
    pub fn document(&self) -> String {
        let mut d = format!(
            "{SLATE_HEAD}\nnonce={}\neffect={}\nrelease={}\nitems={}\n",
            self.nonce,
            self.effect.as_str(),
            self.release,
            self.items.len()
        );
        for it in &self.items {
            d.push_str(&format!(
                "item\nrepo={}\nissue={}\noption={}\ndecision={}\noption-digest={}\nscope={}\n",
                it.repo, it.issue, it.option, it.decision, it.option_digest, it.scope
            ));
            if let Some(explicit) = it.repo_explicit {
                d.push_str(&format!("repo-explicit={explicit}\n"));
            }
        }
        d.push_str(SLATE_TAIL);
        d
    }

    /// What `SLATE_DIGEST=` and the nonce ledger carry.
    #[must_use]
    pub fn digest(&self) -> String {
        sha256_hex(self.document().as_bytes())
    }

    /// Parse a document exactly as [`Slate::document`] writes it.
    ///
    /// # Errors
    ///
    /// The first deviation, named.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut lines = text.lines();
        if lines.next() != Some(SLATE_HEAD) {
            return Err(format!("slate: does not start with `{SLATE_HEAD}`"));
        }
        let nonce = digest_field(&mut lines, "nonce")?;
        let effect =
            Effect::parse(&field(&mut lines, "effect")?).map_err(|e| format!("slate: {e}"))?;
        let release = match field(&mut lines, "release")?.as_str() {
            "true" => true,
            "false" => false,
            other => return Err(format!("slate: `release={other}` (want true|false)")),
        };
        let n: usize = field(&mut lines, "items")?
            .parse()
            .map_err(|_| "slate: `items=` is not a count".to_string())?;
        if n == 0 {
            return Err("slate: `items=0` (a slate has at least one item)".to_string());
        }
        let mut items = Vec::with_capacity(n);
        for _ in 0..n {
            if lines.next() != Some("item") {
                return Err("slate: expected `item`".to_string());
            }
            let repo = field(&mut lines, "repo")?;
            if repo.split('/').count() != 2
                || repo.split('/').any(str::is_empty)
                || repo != repo.to_ascii_lowercase()
            {
                return Err(format!("slate: `repo={repo}` (want lower-case owner/repo)"));
            }
            let issue: u64 = field(&mut lines, "issue")?
                .parse()
                .ok()
                .filter(|i| *i > 0)
                .ok_or("slate: `issue=` is not a positive number")?;
            let option = field(&mut lines, "option")?;
            if !id_is_markable(&option) {
                return Err(format!("slate: `option={option}` is not a valid option id"));
            }
            let decision = digest_field(&mut lines, "decision")?;
            let option_digest = digest_field(&mut lines, "option-digest")?;
            let scope = digest_field(&mut lines, "scope")?;
            let repo_explicit = if lines
                .clone()
                .next()
                .is_some_and(|l| l.starts_with("repo-explicit="))
            {
                match field(&mut lines, "repo-explicit")?.as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    other => {
                        return Err(format!("slate: `repo-explicit={other}` (want true|false)"))
                    }
                }
            } else {
                None
            };
            items.push(SlateItem {
                repo,
                repo_explicit,
                issue,
                option,
                decision,
                option_digest,
                scope,
            });
        }
        if lines.next() != Some(SLATE_TAIL) {
            return Err(format!("slate: does not end with `{SLATE_TAIL}`"));
        }
        if lines.next().is_some() {
            return Err("slate: text after `end`".to_string());
        }
        Ok(Self {
            nonce,
            effect,
            release,
            items,
        })
    }
}

/// The trusted client's public key, resolved from config.
#[derive(Debug, Clone)]
pub struct TrustedKey {
    /// The `id` an attestation's `key=` must name.
    pub id: String,
    key: VerifyingKey,
}

impl TrustedKey {
    /// The key under [`KEY_CONFIG_PATH`], or `None` when none is configured.
    /// A malformed entry is logged and ignored: trust is never widened by a
    /// config that does not parse.
    #[must_use]
    pub fn from_config(effective: &Value) -> Option<Self> {
        let v = get_path(effective, KEY_CONFIG_PATH)?;
        if v.is_null() {
            return None;
        }
        let pair = v.as_object().and_then(|obj| {
            let id = obj.get("id")?.as_str()?.trim();
            let public_key = obj.get("publicKey")?.as_str()?.trim();
            Some((id.to_string(), public_key.to_string()))
        });
        let Some((id, public_key)) = pair else {
            log::warn!(
                "operator_decision: {KEY_CONFIG_PATH} must be an object with `id` and \
                 `publicKey`; ignoring it (#15384)"
            );
            return None;
        };
        match Self::parse(&id, &public_key) {
            Ok(k) => Some(k),
            Err(why) => {
                log::warn!("operator_decision: {KEY_CONFIG_PATH}: {why}; ignoring it (#15384)");
                None
            }
        }
    }

    /// `id` must be markable (it stands in a whitespace-split marker) and
    /// `public_key` must be `ed25519:<64 hex>`.
    ///
    /// # Errors
    ///
    /// Why the pair cannot be a trusted key.
    pub fn parse(id: &str, public_key: &str) -> Result<Self, String> {
        if !id_is_markable(id) {
            return Err(format!(
                "id `{id}` has characters an attestation marker cannot carry (use letters, \
                 digits, . _ : -)"
            ));
        }
        let hex = public_key
            .strip_prefix(ED25519_PREFIX)
            .ok_or_else(|| format!("publicKey must start with `{ED25519_PREFIX}`"))?;
        let bytes = hex::decode(hex).map_err(|e| format!("publicKey is not hex: {e}"))?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| "an Ed25519 public key is 32 bytes".to_string())?;
        let key = VerifyingKey::from_bytes(&arr)
            .map_err(|e| format!("not a valid Ed25519 public key: {e}"))?;
        Ok(Self {
            id: id.to_string(),
            key,
        })
    }
}

/// The bytes a trusted client signs: the domain prefix, the response line and
/// the slate document.
#[must_use]
pub fn signed_message(response: &str, document: &str) -> Vec<u8> {
    let mut m = SIGNED_PREFIX.to_vec();
    m.extend_from_slice(b"response=");
    m.extend_from_slice(response.as_bytes());
    m.push(b'\n');
    m.extend_from_slice(document.as_bytes());
    m
}

/// A parsed attestation file: one marker line, then the slate document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attestation {
    /// The configured key this claims to be signed with.
    pub key_id: String,
    /// The nonce the marker names; must equal the slate's.
    pub nonce: String,
    /// The digest the slate text must hash to.
    pub slate_digest: String,
    /// How the answer was obtained; only [`RESPONSE_OPERATOR`] records.
    pub response: String,
    /// The raw Ed25519 signature (64 bytes).
    pub signature: Vec<u8>,
    /// The slate document as carried, verbatim.
    pub slate_text: String,
}

/// Parse an attestation file.
///
/// # Errors
///
/// Why it is not an attestation: no marker, an unknown or duplicate field, a
/// bad version, or no slate under the marker. The signature and the digest are
/// not checked here; [`Attestation::check`] does that.
pub fn parse_attestation(text: &str) -> Result<Attestation, String> {
    let (head, slate_text) = text
        .split_once('\n')
        .ok_or("the attestation carries no slate under its marker line")?;
    let head = head.trim_end_matches('\r');
    let rest = head
        .trim_start()
        .strip_prefix(ATTESTATION_MARKER)
        .ok_or_else(|| format!("the attestation does not start with `{ATTESTATION_MARKER}`"))?;
    let span = &rest[..rest
        .find("-->")
        .ok_or("the marker is not closed with -->")?];
    let mut v = None;
    let mut key_id = None;
    let mut nonce = None;
    let mut slate_digest = None;
    let mut response = None;
    let mut signature = None;
    for f in span.split_whitespace() {
        let (k, val) = f
            .split_once('=')
            .ok_or_else(|| format!("field `{f}` is not key=value"))?;
        if val.is_empty() {
            return Err(format!("{k}= is empty"));
        }
        let slot: &mut Option<String> = match k {
            "v" => &mut v,
            "key" => &mut key_id,
            "nonce" => &mut nonce,
            "slate" => &mut slate_digest,
            "response" => &mut response,
            "sig" => &mut signature,
            other => return Err(format!("unknown key `{other}`")),
        };
        if slot.replace(val.to_string()).is_some() {
            return Err(format!("duplicate key `{k}`"));
        }
    }
    let req = |o: Option<String>, k: &str| o.ok_or_else(|| format!("missing {k}="));
    if req(v, "v")? != "1" {
        return Err("unsupported attestation version (want v=1)".to_string());
    }
    let nonce = req(nonce, "nonce")?;
    let slate_digest = req(slate_digest, "slate")?;
    for (k, val) in [("nonce", &nonce), ("slate", &slate_digest)] {
        if !is_hex64(val) {
            return Err(format!("{k}= is not a lowercase sha256"));
        }
    }
    let signature = hex::decode(&req(signature, "sig")?)
        .ok()
        .filter(|b| b.len() == 64)
        .ok_or("sig= is not a 128-hex Ed25519 signature")?;
    Ok(Attestation {
        key_id: req(key_id, "key")?,
        nonce,
        slate_digest,
        response: req(response, "response")?,
        signature,
        slate_text: slate_text.to_string(),
    })
}

impl Attestation {
    /// Is this a deliberate operator approval by the trusted client, and of
    /// which slate? The order is the safety property: the named key, the
    /// document's digest, the nonce binding, the response, then the signature.
    /// Nothing here touches the nonce ledger, so an attestation that fails
    /// any check leaves its nonce unused.
    ///
    /// # Errors
    ///
    /// Why the attestation is refused, in that order.
    pub fn check(&self, key: &TrustedKey) -> Result<Slate, String> {
        if self.key_id != key.id {
            return Err(format!(
                "the attestation names key `{}`, not the configured trusted client key `{}`",
                self.key_id, key.id
            ));
        }
        let document = self.slate_text.trim_end();
        if sha256_hex(document.as_bytes()) != self.slate_digest {
            return Err(
                "the slate text does not hash to the attested `slate=` digest: the attestation \
                 was altered"
                    .to_string(),
            );
        }
        let slate = Slate::parse(document).map_err(|e| format!("the attested {e}"))?;
        if slate.nonce != self.nonce {
            return Err("the marker's nonce is not the slate's nonce".to_string());
        }
        if self.response != RESPONSE_OPERATOR {
            return Err(format!(
                "the attestation says its response was `{}`, not the operator's: an \
                 auto-selection is not an operator resolution",
                self.response
            ));
        }
        let signature = Signature::from_slice(&self.signature)
            .map_err(|_| "sig= is not an Ed25519 signature".to_string())?;
        key.key
            .verify(&signed_message(&self.response, document), &signature)
            .map_err(|_| {
                format!(
                    "the signature does not verify under the configured trusted client key `{}`",
                    key.id
                )
            })?;
        Ok(slate)
    }
}

/// Why a nonce cannot be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NonceRefusal {
    /// Never issued, or issued by a ledger that is gone.
    Unknown,
    /// Already taken by a verified attestation.
    Replayed,
    /// Issued longer ago than [`TTL_SECS`].
    Expired,
    /// Issued for a different slate.
    Mismatch,
    /// The ledger could not be read or written; fail closed.
    Store(String),
}

impl fmt::Display for NonceRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown => {
                f.write_str("the attestation's nonce was never issued: run --prepare again")
            }
            Self::Replayed => f.write_str(
                "the attestation's nonce was already used: an attestation confirms one run; \
                 run --prepare again",
            ),
            Self::Expired => f.write_str("the attestation's nonce expired: run --prepare again"),
            Self::Mismatch => f.write_str(
                "the attestation's nonce was issued for a different slate; run --prepare again",
            ),
            Self::Store(why) => write!(f, "the attestation nonce store failed: {why}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Entry {
    slate: String,
    issued_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    used_at: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Ledger {
    #[serde(default)]
    nonces: BTreeMap<String, Entry>,
}

impl Ledger {
    fn expired(entry: &Entry, now: u64) -> bool {
        now.saturating_sub(entry.issued_at) >= TTL_SECS
    }

    fn prune(&mut self, now: u64) {
        self.nonces.retain(|_, e| !Self::expired(e, now));
    }
}

/// The host's record of prepared slates:
/// `<loom dir>/operator-decision-attestations/`, one ledger file under one
/// lock, re-read on every call so two processes see the same nonces.
pub struct NonceStore {
    dir: PathBuf,
}

impl NonceStore {
    /// The store under the resolved loom dir.
    ///
    /// # Errors
    ///
    /// When no loom dir resolves.
    pub fn open() -> Result<Self, String> {
        let root = crate::autonomy_marker::resolve_loom_dir()
            .ok_or("no home directory and no resolvable LOOM_SOCKET_PATH parent")?;
        Ok(Self::at(root.join(STORE_DIR)))
    }

    /// A store at `dir` (tests; the production path is [`Self::open`]).
    #[must_use]
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn lock(&self) -> Result<FileLock, String> {
        FileLock::lock_exclusive(&self.dir.join(".lock"))
            .map_err(|e| format!("locking {}: {e}", self.dir.display()))
    }

    fn load(&self) -> Result<Ledger, String> {
        let path = self.dir.join("nonces.json");
        match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw)
                .map_err(|e| format!("{} does not parse: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Ledger::default()),
            Err(e) => Err(format!("reading {}: {e}", path.display())),
        }
    }

    fn save(&self, ledger: &Ledger) -> Result<(), String> {
        let path = self.dir.join("nonces.json");
        let body = serde_json::to_vec_pretty(ledger).map_err(|e| e.to_string())?;
        write_atomic(&path, &body, AtomicOpts::default())
            .map_err(|e| format!("writing {}: {e}", path.display()))
    }

    /// Issue a fresh nonce bound to the digest `digest_of` computes for it.
    ///
    /// # Errors
    ///
    /// A ledger that cannot be locked, read or written: nothing is issued.
    pub fn issue<F>(&self, digest_of: F, now: u64) -> Result<String, String>
    where
        F: FnOnce(&str) -> String,
    {
        let _lock = self.lock()?;
        let mut ledger = self.load()?;
        ledger.prune(now);
        let nonce = hex::encode(nonce_bytes());
        let slate = digest_of(&nonce).to_ascii_lowercase();
        ledger.nonces.insert(
            nonce.clone(),
            Entry {
                slate,
                issued_at: now,
                used_at: None,
            },
        );
        self.save(&ledger)?;
        Ok(nonce)
    }

    /// Take `nonce` for `slate_digest`: it must have been issued, be unused,
    /// unexpired and bound to that digest. A taken nonce is remembered as used
    /// until it would have expired, so a replay is reported as one.
    ///
    /// # Errors
    ///
    /// [`NonceRefusal`]; the ledger is left unchanged.
    pub fn consume(&self, nonce: &str, slate_digest: &str, now: u64) -> Result<(), NonceRefusal> {
        let io = |e: String| NonceRefusal::Store(e);
        let _lock = self.lock().map_err(io)?;
        let mut ledger = self.load().map_err(io)?;
        let entry = ledger.nonces.get_mut(nonce).ok_or(NonceRefusal::Unknown)?;
        if entry.used_at.is_some() {
            return Err(NonceRefusal::Replayed);
        }
        if Ledger::expired(entry, now) {
            return Err(NonceRefusal::Expired);
        }
        if entry.slate != slate_digest.to_ascii_lowercase() {
            return Err(NonceRefusal::Mismatch);
        }
        entry.used_at = Some(now);
        self.save(&ledger).map_err(io)
    }
}

/// The trusted key and the nonce ledger one attested run checks against.
pub struct Checker<'a> {
    /// The configured trusted client key.
    pub key: &'a TrustedKey,
    /// The host's prepared-slate nonces.
    pub store: &'a NonceStore,
}

impl Checker<'_> {
    /// [`Attestation::check`], then take the nonce.
    ///
    /// # Errors
    ///
    /// Why the attestation is refused; a refused attestation takes nothing.
    pub fn accept(&self, att: &Attestation, now: u64) -> Result<Slate, String> {
        let slate = att.check(self.key)?;
        self.store
            .consume(&slate.nonce, &att.slate_digest, now)
            .map_err(|e| e.to_string())?;
        Ok(slate)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer;

    const A: &str = "acme/widgets";
    const B: &str = "other/repo";

    fn item(repo: &str, issue: u64, option: &str) -> SlateItem {
        SlateItem {
            repo: repo.into(),
            repo_explicit: None,
            issue,
            option: option.into(),
            decision: "1".repeat(64),
            option_digest: "2".repeat(64),
            scope: "3".repeat(64),
        }
    }

    fn slate() -> Slate {
        Slate {
            nonce: "ab".repeat(32),
            effect: Effect::Proceed,
            release: true,
            items: vec![item(A, 7, "keep"), item(B, 12, "drop")],
        }
    }

    fn keypair(seed: u8) -> (TrustedKey, ed25519_dalek::SigningKey) {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let public = format!("{ED25519_PREFIX}{}", hex::encode(sk.verifying_key().to_bytes()));
        let key = TrustedKey::parse("test-client", &public).unwrap();
        (key, sk)
    }

    fn attestation(sk: &ed25519_dalek::SigningKey, s: &Slate) -> String {
        let document = s.document();
        let sig = hex::encode(
            sk.sign(&signed_message(RESPONSE_OPERATOR, &document))
                .to_bytes(),
        );
        format!(
            "{ATTESTATION_MARKER} v=1 key=test-client nonce={} slate={} response={RESPONSE_OPERATOR} sig={sig} -->\n{document}\n",
            s.nonce,
            s.digest()
        )
    }

    fn head(text: &str) -> String {
        text.split_once('\n').unwrap().0.to_string()
    }

    /// The marker line with ` key=value` removed.
    fn without(marker: &str, key: &str) -> String {
        let at = marker.find(&format!(" {key}")).unwrap();
        let end = marker[at + 1..]
            .find(' ')
            .map_or(marker.len(), |p| at + 1 + p);
        format!("{}{}", &marker[..at], &marker[end..])
    }

    #[test]
    fn a_slate_round_trips_through_its_document() {
        let s = slate();
        let doc = s.document();
        assert_eq!(Slate::parse(&doc).unwrap(), s);
        assert_eq!(Slate::parse(&format!("{doc}\n")).unwrap(), s, "the final newline is optional");
        assert_eq!(
            doc,
            "loom-operator-slate v=1\n\
             nonce=abababababababababababababababababababababababababababababababab\n\
             effect=proceed\n\
             release=true\n\
             items=2\n\
             item\nrepo=acme/widgets\nissue=7\noption=keep\ndecision=1111111111111111111111111111111111111111111111111111111111111111\n\
             option-digest=2222222222222222222222222222222222222222222222222222222222222222\n\
             scope=3333333333333333333333333333333333333333333333333333333333333333\n\
             item\nrepo=other/repo\nissue=12\noption=drop\ndecision=1111111111111111111111111111111111111111111111111111111111111111\n\
             option-digest=2222222222222222222222222222222222222222222222222222222222222222\n\
             scope=3333333333333333333333333333333333333333333333333333333333333333\n\
             end"
        );
        assert_eq!(s.digest().len(), 64);
    }

    #[test]
    fn a_slate_document_is_refused_for_every_deviation() {
        let doc = slate().document();
        for bad in [
            doc.replacen("loom-operator-slate v=1", "loom-operator-slate v=2", 1),
            doc.replacen("nonce=", "nonce=zz", 1),
            doc.replacen("effect=proceed", "effect=maybe", 1),
            doc.replacen("release=true", "release=yes", 1),
            doc.replacen("items=2", "items=0", 1),
            doc.replacen("items=2", "items=3", 1),
            doc.replacen("repo=acme/widgets", "repo=Acme/Widgets", 1),
            doc.replacen("repo=acme/widgets", "repo=acme", 1),
            doc.replacen("issue=7", "issue=x", 1),
            doc.replacen("option=keep", "option=keep it", 1),
            doc.replacen("scope=", "scope=ff", 1),
            doc.replacen("item\nrepo=acme", "ITEM\nrepo=acme", 1),
            doc.replacen("end", "the end", 1),
            format!("{doc}\nextra"),
            String::new(),
        ] {
            assert!(Slate::parse(&bad).is_err(), "accepted `{bad}`");
        }
    }

    #[test]
    fn a_trusted_key_needs_a_markable_id_and_an_ed25519_point() {
        let (key, sk) = keypair(1);
        assert_eq!(key.id, "test-client");
        assert_eq!(hex::encode(key.key.to_bytes()), hex::encode(sk.verifying_key().to_bytes()));
        let good = format!("{ED25519_PREFIX}{}", hex::encode(sk.verifying_key().to_bytes()));
        for (id, public) in [
            ("has space", good.as_str()),
            ("", good.as_str()),
            ("k", "ab".repeat(32).as_str()),
            ("k", format!("{ED25519_PREFIX}ab").as_str()),
            ("k", format!("{ED25519_PREFIX}{}", "zz".repeat(32)).as_str()),
            ("k", format!("{ED25519_PREFIX}{}", "ab".repeat(32)).as_str()),
        ] {
            assert!(TrustedKey::parse(id, public).is_err(), "{id} / {public}");
        }
    }

    #[test]
    fn a_key_is_read_from_config_and_a_malformed_one_is_ignored() {
        let (_, sk) = keypair(2);
        let public = format!("{ED25519_PREFIX}{}", hex::encode(sk.verifying_key().to_bytes()));
        let cfg = serde_json::json!({
            "operatorDecision": {"trustedClientKey": {"id": " test-client ", "publicKey": public}}
        });
        assert_eq!(
            TrustedKey::from_config(&cfg).unwrap().key.to_bytes(),
            sk.verifying_key().to_bytes()
        );
        for cfg in [
            serde_json::json!({}),
            serde_json::json!({"operatorDecision": {"trustedClientKey": null}}),
            serde_json::json!({"operatorDecision": {"trustedClientKey": public}}),
            serde_json::json!({"operatorDecision": {"trustedClientKey": {"id": "test-client"}}}),
            serde_json::json!({"operatorDecision": {"trustedClientKey": {"id": "test-client", "publicKey": "nope"}}}),
        ] {
            assert!(TrustedKey::from_config(&cfg).is_none(), "{cfg}");
        }
    }

    #[test]
    fn a_well_formed_attestation_checks_against_its_key() {
        let (key, sk) = keypair(3);
        let s = slate();
        let att = parse_attestation(&attestation(&sk, &s)).unwrap();
        assert_eq!(att.check(&key).unwrap(), s);
        assert_eq!(att.slate_text, format!("{}\n", s.document()));
        assert_eq!(att.nonce, s.nonce);
        assert_eq!(att.slate_digest, s.digest());
        assert_eq!(att.signature.len(), 64);
    }

    #[test]
    fn an_attestation_is_refused_for_a_wrong_key_an_altered_slate_or_an_auto_response() {
        let (key, sk) = keypair(4);
        let (_, other_sk) = keypair(5);
        let s = slate();
        let good = attestation(&sk, &s);
        let parse = |t: &str| parse_attestation(t).unwrap();

        let (other_id, _) = keypair(6);
        let other_id = TrustedKey::parse(
            "other-client",
            &format!("{ED25519_PREFIX}{}", hex::encode(other_id.key.to_bytes())),
        )
        .unwrap();
        let why = parse(&good).check(&other_id).unwrap_err();
        assert!(why.contains("not the configured trusted client key `other-client`"), "{why}");
        let why = parse(&good).check(&keypair(6).0).unwrap_err();
        assert!(why.contains("does not verify"), "the same id under another key: {why}");
        let why = parse(&attestation(&other_sk, &s)).check(&key).unwrap_err();
        assert!(why.contains("does not verify"), "signed by another key: {why}");
        let why = parse(&good.replacen("key=test-client", "key=someone-else", 1))
            .check(&key)
            .unwrap_err();
        assert!(why.contains("names key `someone-else`"), "{why}");

        for altered in [
            good.replacen("option=keep", "option=drop", 1),
            good.replacen("issue=7", "issue=8", 1),
            good.replacen("release=true", "release=false", 1),
            good.replacen("items=2", "items=1", 1),
            format!("{good}extra"),
        ] {
            let why = parse(&altered).check(&key).unwrap_err();
            assert!(why.contains("altered"), "{why}");
        }

        // Signed over the document, but the marker names another nonce.
        let document = s.document();
        let sig = hex::encode(
            sk.sign(&signed_message(RESPONSE_OPERATOR, &document))
                .to_bytes(),
        );
        let other_nonce = "cd".repeat(32);
        let text = format!(
            "{ATTESTATION_MARKER} v=1 key=test-client nonce={other_nonce} slate={} \
             response={RESPONSE_OPERATOR} sig={sig} -->\n{document}\n",
            s.digest()
        );
        let why = parse(&text).check(&key).unwrap_err();
        assert!(why.contains("not the slate's nonce"), "{why}");

        let auto = parse(&good.replacen("response=operator", "response=auto", 1));
        let why = auto.check(&key).unwrap_err();
        assert!(why.contains("auto-selection"), "{why}");

        let sig_at = head(&good).find("sig=").unwrap() + 4;
        let mut flipped = good.clone();
        let flipped_hex = if &flipped[sig_at..sig_at + 1] == "0" {
            "1"
        } else {
            "0"
        };
        flipped.replace_range(sig_at..sig_at + 1, flipped_hex);
        let why = parse(&flipped).check(&key).unwrap_err();
        assert!(why.contains("does not verify"), "{why}");
    }

    #[test]
    fn an_attestation_that_does_not_parse_is_named() {
        let (_, sk) = keypair(7);
        let good = attestation(&sk, &slate());
        let only_head = || head(&good) + "\n";
        for (bad, want) in [
            (String::from("slate only\n"), "does not start"),
            (head(&good), "no slate"),
            (without(&only_head(), "sig="), "missing sig="),
            (without(&only_head(), "key="), "missing key="),
            (only_head().replace("key=", "keys="), "unknown key `keys`"),
            (
                only_head().replace(ATTESTATION_MARKER, &format!("{ATTESTATION_MARKER} extra=1")),
                "unknown key",
            ),
            (only_head().replace("v=1", "v=1 v=1"), "duplicate key"),
            (only_head().replace("v=1", "v=2"), "version"),
            (only_head().replace(" -->", ""), "closed"),
            (only_head().replace("sig=", "sig=zz"), "sig="),
            (only_head().replace("nonce=", "nonce=zz"), "nonce="),
            (only_head().replace("response=operator", "response="), "response= is empty"),
            ("<!-- loom:operator-resolution -->\n".to_string(), "does not start"),
        ] {
            let why = parse_attestation(&bad).unwrap_err();
            assert!(why.contains(want), "{why}");
        }
        assert!(parse_attestation(&good).is_ok());
        assert!(parse_attestation(&format!("\n{good}")).is_err(), "a leading line");
    }

    fn digest_of(nonce: &str) -> String {
        sha256_hex(nonce.as_bytes())
    }

    #[test]
    fn a_nonce_is_issued_once_taken_once_and_bound_to_its_slate() {
        let dir = tempfile::tempdir().unwrap();
        let store = NonceStore::at(dir.path());
        let other = NonceStore::at(dir.path());
        let n1 = store.issue(digest_of, 1_000).unwrap();
        let n2 = store.issue(digest_of, 1_000).unwrap();
        assert_ne!(n1, n2);
        assert_eq!((n1.len(), n2.len()), (64, 64));
        assert!(is_hex64(&n1) && is_hex64(&n2));

        let d1 = digest_of(&n1);
        assert_eq!(other.consume(&n1, &"0".repeat(64), 1_001), Err(NonceRefusal::Mismatch));
        assert_eq!(store.consume(&"0".repeat(32), &d1, 1_001), Err(NonceRefusal::Unknown));
        assert_eq!(other.consume(&n1, &d1, 1_000 + TTL_SECS), Err(NonceRefusal::Expired));
        other.consume(&n1, &d1, 1_001).unwrap();
        assert_eq!(
            store.consume(&n1, &d1, 1_002),
            Err(NonceRefusal::Replayed),
            "seen from another instance of the store"
        );
        other.consume(&n2, &digest_of(&n2), 1_003).unwrap();
    }

    #[test]
    fn a_nonce_leaves_the_ledger_once_expired() {
        let dir = tempfile::tempdir().unwrap();
        let store = NonceStore::at(dir.path());
        let n = store.issue(digest_of, 10).unwrap();
        let d = digest_of(&n);
        store.consume(&n, &d, 10 + TTL_SECS - 1).unwrap();
        assert_eq!(store.consume(&n, &d, 10 + TTL_SECS - 1), Err(NonceRefusal::Replayed));
        let fresh = store.issue(digest_of, 10 + TTL_SECS).unwrap();
        assert_eq!(
            store.consume(&n, &d, 10 + TTL_SECS),
            Err(NonceRefusal::Unknown),
            "pruned by the later issue"
        );
        store
            .consume(&fresh, &digest_of(&fresh), 10 + TTL_SECS)
            .unwrap();
        assert_eq!(
            store.consume(&fresh, &digest_of(&fresh), 10 + TTL_SECS),
            Err(NonceRefusal::Replayed)
        );
    }

    #[test]
    fn exactly_one_of_many_concurrent_consumers_takes_a_nonce() {
        let dir = tempfile::tempdir().unwrap();
        let store = NonceStore::at(dir.path());
        let n = store.issue(digest_of, 5).unwrap();
        let d = digest_of(&n);
        let path = dir.path();
        let taken = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (n, d) = (n.clone(), d.clone());
                    scope.spawn(move || NonceStore::at(path).consume(&n, &d, 6).is_ok())
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|ok| *ok)
                .count()
        });
        assert_eq!(taken, 1);
    }

    #[test]
    fn an_unreadable_ledger_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = NonceStore::at(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(dir.path().join("nonces.json"), "{not json").unwrap();
        assert!(store.issue(digest_of, 1).is_err());
        assert!(matches!(
            store.consume(&"ab".repeat(32), &"cd".repeat(32), 1),
            Err(NonceRefusal::Store(_))
        ));
    }

    #[test]
    fn the_verifier_checks_before_it_takes() {
        let dir = tempfile::tempdir().unwrap();
        let store = NonceStore::at(dir.path());
        let (key, sk) = keypair(8);
        let base = slate();
        let nonce = store
            .issue(
                |n| {
                    let mut s = base.clone();
                    s.nonce = n.to_string();
                    s.digest()
                },
                100,
            )
            .unwrap();
        let mut prepared = base.clone();
        prepared.nonce = nonce.clone();
        let att = parse_attestation(&attestation(&sk, &prepared)).unwrap();
        let v = Checker {
            key: &key,
            store: &store,
        };

        let mut other = prepared.clone();
        other.release = false;
        let signed_other = parse_attestation(&attestation(&sk, &other)).unwrap();
        let why = v.accept(&signed_other, 101).unwrap_err();
        assert!(why.contains("different slate"), "{why}");

        let mut resigned = prepared.clone();
        resigned.nonce = "ef".repeat(32);
        let why = v
            .accept(&parse_attestation(&attestation(&sk, &resigned)).unwrap(), 101)
            .unwrap_err();
        assert!(why.contains("never issued"), "{why}");

        assert_eq!(v.accept(&att, 100 + TTL_SECS).unwrap_err(), NonceRefusal::Expired.to_string());
        assert_eq!(v.accept(&att, 101).unwrap(), prepared);
        assert_eq!(v.accept(&att, 102).unwrap_err(), NonceRefusal::Replayed.to_string());
    }
}
