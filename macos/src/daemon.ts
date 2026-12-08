// Starting the daemon the window talks to.
//
// The window's own script cannot start a process: a packaged app refuses
// every `process.spawn`, including the binary it shipped. `loom-native` is
// Rust in the same process, so it can. It copies the bundled daemon to
// `~/.local/bin/loom`, marks that executable, and starts it. That path is
// also the command a terminal runs.

import { mkdir, writeFile } from "fs/promises";
import process from "process";
import { Daemon } from "loom-native";

import daemonBinary from "../bin/loom?url";

const PORT = 3427;

export interface DaemonStart {
  address: string;
  started: boolean;
  note: string | null;
  /** The daemon token, read from the file the daemon writes. Every `/api` route requires it. */
  token: string | null;
}

async function answering(address: string, token: string | null): Promise<boolean> {
  try {
    const headers: Record<string, string> = {};
    if (token) headers.authorization = `Bearer ${token}`;
    const res = await fetch(`${address}/api/status`, { headers });
    return res.ok;
  } catch {
    return false;
  }
}

/**
 * A real path of the bundled daemon.
 *
 * `fetch` of the imported asset redirects to the file in the package,
 * `Contents/Resources/nsh/assets/bin/loom`. When it does not, the bytes are
 * written under the home directory and that path is the one the starter runs.
 */
async function bundledPath(): Promise<string> {
  const res = await fetch(daemonBinary);
  const url = res.url;
  if (url.startsWith("file://")) return decodeURIComponent(url.slice("file://".length));
  if (url.startsWith("/")) return url;
  const home = process.env.HOME;
  if (!home) throw new Error("the app did not ship a runnable daemon");
  const dest = `${home}/.local/share/loom/loom`;
  await mkdir(`${home}/.local/share/loom`, { recursive: true });
  await writeFile(dest, new Uint8Array(await res.arrayBuffer()));
  return dest;
}

/**
 * Makes sure a daemon is answering. Starts the one the app ships when nothing
 * is, and returns the address the window should use.
 */
async function daemonToken(): Promise<string | null> {
  const home = process.env.HOME;
  if (!home) return null;
  try {
    const { readFile } = await import("fs/promises");
    const text = await readFile(`${home}/.config/loom/token`, "utf8");
    const token = text.trim();
    return token.length > 0 ? token : null;
  } catch {
    return null;
  }
}

export async function ensureDaemon(): Promise<DaemonStart> {
  const address = `http://127.0.0.1:${PORT}`;
  const token = await daemonToken();
  if (await answering(address, token)) return { address, started: false, note: null, token };
  if (process.platform !== "macos" && process.platform !== "linux") {
    return { address, started: false, note: "this window starts the daemon on macOS", token };
  }
  try {
    // The native starter finds the binary next to the app. The script has no
    // path to it: fetching the asset does not answer in a packaged app.
    try {
      await Daemon.start("");
    } catch (e) {
      const message = e instanceof Error ? e.message : String(e);
      return { address, started: false, note: `start: ${message}`, token };
    }
    const start = Date.now();
    while (Date.now() - start < 8000) {
      const token = await daemonToken();
      if (await answering(address, token)) return { address, started: true, note: null, token };
      await new Promise((resolve) => setTimeout(resolve, 150));
    }
    return { address, started: false, note: "the daemon did not answer", token };
  } catch (e) {
    const message = e instanceof Error ? e.message : String(e);
    return { address, started: false, note: message, token };
  }
}
