// Speaks the slice of MCP loom speaks, and refuses initialize unless the
// process environment has LOOM_TOKEN set to the one value this file
// expects. The value is not a secret; the point is that loom passed it.
import { createInterface } from "node:readline";

const expected = "right-token";
const got = process.env.LOOM_TOKEN ?? "";
const lines = createInterface({ input: process.stdin });
for await (const line of lines) {
  if (!line.trim()) continue;
  const msg = JSON.parse(line);
  if (msg.id == null) continue;
  if (got !== expected) {
    const message = got ? "token rejected" : "token missing";
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, error: { code: -32001, message } }) + "\n");
    continue;
  }
  if (msg.method === "initialize") {
    process.stdout.write(JSON.stringify({
      jsonrpc: "2.0", id: msg.id,
      result: { protocolVersion: "2025-06-18", capabilities: { tools: {} }, serverInfo: { name: "gated", version: "1" } },
    }) + "\n");
  } else if (msg.method === "tools/list") {
    process.stdout.write(JSON.stringify({
      jsonrpc: "2.0", id: msg.id,
      result: { tools: [{ name: "ping", description: "authed", inputSchema: { type: "object", properties: {} } }] },
    }) + "\n");
  } else {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: {} }) + "\n");
  }
}
