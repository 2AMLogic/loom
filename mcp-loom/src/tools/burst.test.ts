/**
 * Tests for the captain burst tools (issue #17560).
 *
 * The contract, asserted here: the tools are the shell's `loom-daemon burst`
 * for an attended session. They send the verb exactly as the daemon's
 * `BurstVerb` reads it, and they hand back the CLI's own answer — a refusal
 * (the store's maximum, no definition, a host that is not the captain) is
 * never rendered as a start, and an unreachable daemon is never rendered as
 * "nothing is running" (`.loom/docs/fail-closed.md`).
 */

import { afterEach, describe, expect, it, vi } from "vitest";

const sendDaemonRequest = vi.hoisted(() => vi.fn());
vi.mock("../shared/daemon.js", () => ({ sendDaemonRequest }));

import {
  BURST_EXIT,
  BURST_TIMEOUT_MS,
  burstTools,
  handleBurstTool,
  parseBurstArgs,
  renderBurstReply,
  toolName,
  type BurstReply,
  type BurstVerb,
} from "./burst.js";

const CLI_REFUSAL =
  "burst on refused: ending 2h from now would make this burst 2h45m long, and the store " +
  "allows 2h. It may run until 2026-12-21T11:00:00Z at the latest. The burst still ends at " +
  "2026-12-21T11:00:00Z.";

afterEach(() => {
  vi.clearAllMocks();
});

function on(reason = "quota"): BurstVerb {
  return { verb: "on", reason };
}

describe("tool surface", () => {
  it("advertises on, off and status, and only those", () => {
    expect(burstTools.map((t) => t.name)).toEqual(["burst_on", "burst_off", "burst_status"]);
    for (const tool of burstTools) {
      expect(tool.inputSchema.additionalProperties).toBe(false);
    }
    expect(toolName({ verb: "status" })).toBe("burst_status");
  });

  it("requires a reason for the two verbs the captain records", () => {
    expect(burstTools.find((t) => t.name === "burst_on")?.inputSchema.required).toEqual(["reason"]);
    expect(burstTools.find((t) => t.name === "burst_off")?.inputSchema.required).toEqual(["reason"]);
  });
});

describe("parseBurstArgs", () => {
  it("passes only what was given, so the daemon's defaults apply", () => {
    expect(parseBurstArgs("burst_on", { reason: "quota" })).toEqual({ verb: on() });
    expect(parseBurstArgs("burst_on", { reason: "quota", hours: 1.5, by: "alice" })).toEqual({
      verb: { verb: "on", reason: "quota", hours: 1.5, by: "alice" },
    });
    expect(parseBurstArgs("burst_off", { reason: "done", by: "" })).toEqual({
      verb: { verb: "off", reason: "done", by: undefined },
    });
    expect(parseBurstArgs("burst_status")).toEqual({ verb: { verb: "status", json: false } });
    expect(parseBurstArgs("burst_status", { json: true })).toEqual({
      verb: { verb: "status", json: true },
    });
  });

  it("refuses a missing reason rather than sending one the ledger would reject", () => {
    for (const name of ["burst_on", "burst_off"]) {
      for (const args of [undefined, {}, { reason: "" }, { reason: "  " }, { reason: 7 }]) {
        const parsed = parseBurstArgs(name, args);
        expect("error" in parsed, `${name} ${JSON.stringify(args)}`).toBe(true);
      }
    }
    expect(parseBurstArgs("burst_nope", {})).toHaveProperty("error");
  });

  it("drops an unusable hours instead of inventing one", () => {
    expect(parseBurstArgs("burst_on", { reason: "q", hours: "2" })).toEqual({ verb: on("q") });
    expect(parseBurstArgs("burst_on", { reason: "q", hours: NaN })).toEqual({ verb: on("q") });
  });
});

describe("renderBurstReply", () => {
  it("is the CLI's own line when the verb was done", () => {
    const stdout = "burst started: active until 2026-12-21T10:00:00Z (1h), by alice: quota";
    expect(renderBurstReply(on(), { code: 0, stdout, stderr: "" })).toBe(stdout);
  });

  it("a status is the CLI's status text, deadline included", () => {
    const stdout =
      "burst: active\n  started   2026-12-21T09:00:00Z\n  until     2026-12-21T10:00:00Z (42m left)";
    expect(renderBurstReply({ verb: "status" }, { code: 0, stdout, stderr: "" })).toBe(stdout);
  });

  it.each([
    { code: BURST_EXIT.NOT_CAPTAIN, why: "this host is not the fleet captain, so nothing changed" },
    { code: BURST_EXIT.NO_CAPTAIN, why: "no fleet captain is configured, so nothing changed" },
    {
      code: BURST_EXIT.REFUSED,
      why: "refused by the burst definition; the deadline that stands is unchanged",
    },
    { code: BURST_EXIT.USAGE, why: "error" },
  ])("code $code is reported as a refusal with its meaning, never as a start", ({ code, why }) => {
    const text = renderBurstReply(on("a bit more"), { code, stdout: "", stderr: CLI_REFUSAL });
    expect(text).toContain(`burst on did not change the burst (exit ${code}, ${why}).`);
    expect(text).toContain(CLI_REFUSAL);
    expect(text).not.toContain("burst started");
  });
});

describe("handleBurstTool", () => {
  it("sends the verb to the daemon with the bound a store read needs, and returns the CLI's line", async () => {
    sendDaemonRequest.mockResolvedValueOnce({
      type: "Burst",
      payload: {
        code: 0,
        stdout: "burst started: active until 2026-12-21T10:00:00Z (1h), by alice: quota",
        stderr: "",
      },
    });

    const [result] = await handleBurstTool("burst_on", { reason: "quota", by: "alice" });

    expect(sendDaemonRequest).toHaveBeenCalledWith(
      { type: "Burst", payload: { verb: "on", reason: "quota", by: "alice" } },
      BURST_TIMEOUT_MS
    );
    expect(result.text).toBe("burst started: active until 2026-12-21T10:00:00Z (1h), by alice: quota");
  });

  it("an over-limit extension through MCP is the CLI's refusal, with the deadline preserved", async () => {
    sendDaemonRequest.mockResolvedValueOnce({
      type: "Burst",
      payload: { code: BURST_EXIT.REFUSED, stdout: "", stderr: CLI_REFUSAL },
    });

    const [result] = await handleBurstTool("burst_on", { hours: 2, reason: "a bit more" });

    expect(sendDaemonRequest).toHaveBeenCalledWith(
      { type: "Burst", payload: { verb: "on", hours: 2, reason: "a bit more" } },
      BURST_TIMEOUT_MS
    );
    expect(result.text).toContain(`exit ${BURST_EXIT.REFUSED}`);
    expect(result.text).toContain(CLI_REFUSAL);
    expect(result.text).toContain("The burst still ends at 2026-12-21T11:00:00Z.");
  });

  it("a crew host's start is refused and says where to run it", async () => {
    const stderr =
      "burst on refused: this host (loom-worker-2) is not the fleet captain. The captain, " +
      "loom-worker-1, owns the burst: run this there.";
    sendDaemonRequest.mockResolvedValueOnce({
      type: "Burst",
      payload: { code: BURST_EXIT.NOT_CAPTAIN, stdout: "", stderr },
    });

    const [result] = await handleBurstTool("burst_on", { reason: "mine" });

    expect(result.text).toContain(`exit ${BURST_EXIT.NOT_CAPTAIN}`);
    expect(result.text).toContain(stderr);
    expect(result.text).not.toContain("burst started");
  });

  it("a missing reason never reaches the daemon", async () => {
    const [result] = await handleBurstTool("burst_off", {});
    expect(sendDaemonRequest).not.toHaveBeenCalled();
    expect(result.text).toContain("burst_off needs a `reason`");
  });

  it("a daemon that answers without a burst reply is reported, not read as inactive", async () => {
    sendDaemonRequest.mockResolvedValueOnce({ type: "Success" });
    const [result] = await handleBurstTool("burst_status");
    expect(result.text).toContain("Error: burst status");
    expect(result.text).toContain("loom-daemon burst");
    expect(result.text).not.toContain("burst: inactive");
  });

  it("a daemon error frame names the failure", async () => {
    sendDaemonRequest.mockResolvedValueOnce({ type: "Error", message: "burst: the daemon could not run the verb: panicked" });
    const [result] = await handleBurstTool("burst_status");
    expect(result.text).toContain("panicked");
  });

  it("an unreachable daemon is never rendered as 'no burst is active'", async () => {
    sendDaemonRequest.mockRejectedValueOnce(new Error("connect ENOENT /tmp/loom-daemon.sock"));
    const [result] = await handleBurstTool("burst_status");
    expect(result.text).toContain("could not reach the daemon (connect ENOENT /tmp/loom-daemon.sock)");
    expect(result.text).toContain("loom-daemon burst status");
    expect(result.text).not.toContain("inactive");
  });
});

describe("wire shape", () => {
  // The daemon's `types.rs` `BurstVerb` is `#[serde(tag = "verb")]` with
  // `hours`, `by` and `json` optional and `reason` required on `on`/`off`.
  it("a reply round-trips as the Rust types name it", () => {
    const reply: BurstReply = { code: 5, stdout: "", stderr: "burst on refused: no burst" };
    expect(JSON.parse(JSON.stringify({ type: "Burst", payload: reply }))).toEqual({
      type: "Burst",
      payload: { code: 5, stdout: "", stderr: "burst on refused: no burst" },
    });
  });
});
