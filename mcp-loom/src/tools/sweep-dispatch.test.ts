import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { build } from "esbuild";
import { expect, it } from "vitest";

it("dispatches through stdio with the default MCP deadline and a long workspace window", async () => {
  const dir = await mkdtemp(join(tmpdir(), "loom-mcp-dispatch-"));
  const socketPath = join(dir, "daemon.sock");
  const bundle = join(dir, "mcp.mjs");
  const client = new Client({ name: "dispatch-test", version: "1" });
  const workspaceWindowSecs = 180;
  let received: unknown;
  const daemon = createServer((socket) => {
    socket.setEncoding("utf8");
    let input = "";
    socket.on("data", (chunk) => {
      input += chunk;
      if (!input.endsWith("\n")) return;

      const request = JSON.parse(input);
      received = request;
      const budget = request.payload.maintenance_budget_secs;
      // Model the daemon's negotiation without sleeping through the whole
      // window. A 30-second ordinary ack leaves 25 seconds for maintenance.
      const fits = Number.isInteger(budget) &&
        30 + Math.min(workspaceWindowSecs, budget) <= 55 &&
        !request.payload.maintenance_notice;
      const reply = fits ? {
        type: "SweepDispatched",
        payload: { sweep_id: "bounded-dispatch", pid: 123, token_name: "fixture", log_path: "fixture.log" },
      } : {
        type: "Error",
        payload: { message: "maintenance would run past the MCP reply budget" },
      };
      socket.end(JSON.stringify(reply) + "\n");
    });
  });

  try {
    await build({
      entryPoints: [fileURLToPath(new URL("../index.ts", import.meta.url))],
      bundle: true,
      platform: "node",
      format: "esm",
      outfile: bundle,
    });
    await new Promise<void>((resolve, reject) => {
      daemon.once("error", reject);
      daemon.listen(socketPath, resolve);
    });
    await client.connect(new StdioClientTransport({
      command: process.execPath,
      args: [bundle],
      env: { LOOM_SOCKET_PATH: socketPath, LOOM_DAEMON_IPC_TIMEOUT_MS: "" },
    }));
    const result = await client.callTool({
      name: "dispatch_sweep",
      arguments: { kind: { Issue: 42 }, idempotency_key: "fixture" },
    });

    expect(result.content).toEqual([
      { type: "text", text: expect.stringContaining("Sweep ID:   bounded-dispatch") },
    ]);
    expect(received).toMatchObject({
      type: "DispatchSweep",
      payload: { maintenance_budget_secs: 25, idempotency_key: "fixture" },
    });
  } finally {
    await client.close();
    if (daemon.listening) {
      await new Promise<void>((resolve) => daemon.close(() => resolve()));
    }
    await rm(dir, { recursive: true, force: true });
  }
}, 15_000);
