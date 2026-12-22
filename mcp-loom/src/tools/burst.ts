/**
 * Captain burst tools for the Loom MCP server (issue #17560).
 *
 * `loom-daemon burst on | off | status` is the operator's switch for a
 * captain-managed burst (#17557). An attended MCP session needs the same
 * controls as the shell and the same refusals, so these tools front the
 * daemon's `Request::Burst` over its Unix socket: the daemon runs the verb on
 * its own workspace through the very code the CLI runs, over the captain's
 * own ledger. A burst started here is the one `loom-daemon burst status`
 * shows from a shell, with the same absolute deadline, and a refusal (over
 * the store's maximum, no burst defined, a host that is not the captain) is
 * the CLI's own wording, with the CLI's exit code.
 */

import type { Tool } from "@modelcontextprotocol/sdk/types.js";

import { sendDaemonRequest } from "../shared/daemon.js";

/** A `Request::Burst` verb, as `types.rs`'s `BurstVerb` carries it. */
export type BurstVerb =
  | { verb: "on"; hours?: number; reason: string; by?: string }
  | { verb: "off"; reason: string; by?: string }
  | { verb: "status"; json?: boolean };

/** `Response::Burst`'s payload (`BurstReply`, types.rs). */
export interface BurstReply {
  /** The code `loom-daemon burst` exits with for this verb. */
  code: number;
  /** What the CLI prints on stdout. */
  stdout: string;
  /** What the CLI prints on stderr: a refusal's or an error's wording. */
  stderr: string;
}

/** `loom-daemon burst`'s exit codes (`burst_cmd.rs`). */
export const BURST_EXIT = {
  DONE: 0,
  /** An unusable flag, or a workspace, store or ledger that could not be read or written. */
  USAGE: 2,
  /** A captain is configured and this host is not it. */
  NOT_CAPTAIN: 3,
  /** No fleet captain is configured. */
  NO_CAPTAIN: 4,
  /** Refused by the store's definition: none, malformed, over its maximum, or an `on` that would not move the deadline later. */
  REFUSED: 5,
} as const;

/**
 * The verb may contact the forge for a stale store snapshot, as the CLI's
 * default does, and takes the ledger lock: the same bound `dispatch_sweep`
 * allows a request that does real work in the daemon.
 */
export const BURST_TIMEOUT_MS = 30_000;

/** The MCP tool name a verb is served under. */
export function toolName(verb: BurstVerb): string {
  return `burst_${verb.verb}`;
}

/**
 * Render a reply for the agent: the CLI's own line on success; on a
 * non-zero code the CLI's stderr, prefixed with what the code means so a
 * refusal is never read as a start.
 */
export function renderBurstReply(verb: BurstVerb, reply: BurstReply): string {
  const name = `burst ${verb.verb}`;
  if (reply.code === BURST_EXIT.DONE) {
    return reply.stdout || `${name}: done`;
  }
  const meaning = (() => {
    switch (reply.code) {
      case BURST_EXIT.NOT_CAPTAIN:
        return "this host is not the fleet captain, so nothing changed";
      case BURST_EXIT.NO_CAPTAIN:
        return "no fleet captain is configured, so nothing changed";
      case BURST_EXIT.REFUSED:
        return "refused by the burst definition; the deadline that stands is unchanged";
      default:
        return "error";
    }
  })();
  return `${name} did not change the burst (exit ${reply.code}, ${meaning}).\n${reply.stderr}`;
}

/** Read `args.by` as the wire verb takes it; absent stays absent. */
function optionalString(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

/**
 * `args.reason`, which the captain's history keeps: absent for anything
 * but a string with something in it, as the daemon's `Request::new` trims
 * and refuses a blank one.
 */
function reason(value: unknown): string | undefined {
  return typeof value === "string" && value.trim().length > 0 ? value : undefined;
}

function optionalHours(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

/** Validate the tool's arguments into a wire verb, or say what is missing. */
export function parseBurstArgs(
  name: string,
  args?: Record<string, unknown>
): { verb: BurstVerb } | { error: string } {
  const why = reason(args?.reason);
  switch (name) {
    case "burst_on":
      if (!why) {
        return { error: "burst_on needs a `reason` (recorded in the captain's history)." };
      }
      return {
        verb: {
          verb: "on",
          reason: why,
          hours: optionalHours(args?.hours),
          by: optionalString(args?.by),
        },
      };
    case "burst_off":
      if (!why) {
        return { error: "burst_off needs a `reason` (recorded in the captain's history)." };
      }
      return { verb: { verb: "off", reason: why, by: optionalString(args?.by) } };
    case "burst_status":
      return { verb: { verb: "status", json: args?.json === true } };
    default:
      return { error: `Unknown burst tool: ${name}` };
  }
}

export const burstTools: Tool[] = [
  {
    name: "burst_on",
    description:
      "Start the fleet's captain-managed burst, or extend the one that is running (#17557, #17560). " +
      "Run on the fleet captain: the daemon refuses (exit 3) on any other host, and a store with no " +
      "`burst` definition is refused (exit 5). With no burst running it starts one of `hours` (the store's " +
      "default when omitted); over a running burst it asks for `hours` from now, accepted only when that is " +
      "later than the current deadline and the whole burst stays within the store's maximum — otherwise the " +
      "request is refused and the deadline stands. The same interval `loom-daemon burst status` shows " +
      "from a shell, with the same absolute deadline.",
    inputSchema: {
      type: "object",
      properties: {
        hours: {
          type: "number",
          description:
            "How long, in hours (fractions allowed). Defaults to the store's `burst.default_hours` for a " +
            "start; over a running burst, the end this long from now.",
        },
        reason: {
          type: "string",
          description: "Why, in one line: recorded in the captain's history and shown by `burst_status`.",
        },
        by: {
          type: "string",
          description: "Who is asking. Defaults to the host's identity.",
        },
      },
      required: ["reason"],
      additionalProperties: false,
    },
  },
  {
    name: "burst_off",
    description:
      "End the running burst now (#17557, #17560). With none running it changes nothing. The reason is " +
      "recorded in the captain's history; refused (exit 3) on a host that is not the fleet captain.",
    inputSchema: {
      type: "object",
      properties: {
        reason: {
          type: "string",
          description: "Why, in one line: recorded in the captain's history.",
        },
        by: {
          type: "string",
          description: "Who is asking. Defaults to the host's identity.",
        },
      },
      required: ["reason"],
      additionalProperties: false,
    },
  },
  {
    name: "burst_status",
    description:
      "Whether a burst is running on this host's fleet, since when, its absolute deadline, who started it " +
      "and why — the same answer `loom-daemon burst status` prints (#17557, #17560). `json: true` returns " +
      "the `--json` form. On a host that is not the captain the daemon refuses (exit 3): the captain owns " +
      "the answer. For the burst a crew daemon applies, read `daemon_status`.",
    inputSchema: {
      type: "object",
      properties: {
        json: {
          type: "boolean",
          description: "Return `burst status --json` (structured) instead of the text form.",
        },
      },
      additionalProperties: false,
    },
  },
];

/**
 * Handle the burst tools: one `Request::Burst` round trip against the
 * daemon's IPC socket, answered with the CLI's own wording.
 */
export async function handleBurstTool(
  name: string,
  args?: Record<string, unknown>
): Promise<{ type: "text"; text: string }[]> {
  const parsed = parseBurstArgs(name, args);
  if ("error" in parsed) {
    return [{ type: "text", text: `Error: ${parsed.error}` }];
  }
  try {
    const response = (await sendDaemonRequest(
      { type: "Burst", payload: parsed.verb },
      BURST_TIMEOUT_MS
    )) as { type: string; payload?: BurstReply | null; message?: string };
    if (response?.type === "Burst" && response.payload) {
      return [{ type: "text", text: renderBurstReply(parsed.verb, response.payload) }];
    }
    const detail =
      response?.type === "Error"
        ? response.message
        : "it carried no burst reply — it may predate the burst surface (#17560); run `loom-daemon burst` on the host instead";
    return [{ type: "text", text: `Error: burst ${parsed.verb.verb}: the daemon answered but ${detail}.` }];
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return [
      {
        type: "text",
        text:
          `Error: burst ${parsed.verb.verb}: could not reach the daemon (${message}). ` +
          `Run \`loom-daemon burst ${parsed.verb.verb}\` on the fleet captain instead.`,
      },
    ];
  }
}
