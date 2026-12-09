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

/** The port the window starts a daemon on, when nothing has written one. */
export const DEFAULT_PORT = 3427;

export interface DaemonStart {
  address: string;
  started: boolean;
  note: string | null;
  /** The daemon token, read from the file the daemon writes. Every `/api` route requires it. */
  token: string | null;
}

/** What the probe learned. `unauthorized` is a daemon that answered 401. */
type Probe = "up" | "unauthorized" | "down";

async function probe(address: string, token: string | null): Promise<Probe> {
  try {
    const headers: Record<string, string> = {};
    if (token) headers.authorization = `Bearer ${token}`;
    const res = await fetch(`${address}/api/status`, { headers });
    if (res.ok) return "up";
    // A 401 is a daemon. The token this window read is not the one it
    // holds, which is what `LOOM_HOME` or `XDG_CONFIG_HOME` does: the file
    // at `~/.config/loom/token` is a different daemon's, or nobody's.
    if (res.status === 401) return "unauthorized";
    return "down";
  } catch {
    return "down";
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
 * The state directory the daemon uses: `LOOM_HOME`, then
 * `$XDG_CONFIG_HOME/loom`, then `~/.config/loom`. The token and the bound
 * address are both read from here. Reading only `~/.config/loom` is how a
 * daemon started with either of the first two looked like none, and the
 * window started a second one.
 */
function stateDir(): string | null {
  if (process.env.LOOM_HOME) return process.env.LOOM_HOME;
  if (process.env.XDG_CONFIG_HOME) return `${process.env.XDG_CONFIG_HOME}/loom`;
  if (process.env.HOME) return `${process.env.HOME}/.config/loom`;
  return null;
}

async function daemonToken(): Promise<string | null> {
  const dir = stateDir();
  if (!dir) return null;
  try {
    const { readFile } = await import("fs/promises");
    const text = await readFile(`${dir}/token`, "utf8");
    const token = text.trim();
    return token.length > 0 ? token : null;
  } catch {
    return null;
  }
}

/**
 * Makes sure a daemon is answering, and starts the one the app ships when
 * nothing is. A 401 is a daemon this window cannot authenticate to, so it
 * is not started again: copying the binary and racing the port is what a
 * probe that only accepts 2xx did.
 */
/**
 * The address a running daemon bound, from the file it writes next to its
 * token. Absent when no daemon has started here, in which case the window
 * uses [`DEFAULT_PORT`]. A `loom.json` that names another port is not this:
 * probing the default and starting a second daemon is what that did.
 */
export async function boundAddress(): Promise<string | null> {
  const dir = stateDir();
  if (!dir) return null;
  try {
    const { readFile } = await import("fs/promises");
    const text = await readFile(`${dir}/listen`, "utf8");
    const addr = text.trim();
    return addr.length > 0 ? `http://${addr}` : null;
  } catch {
    return null;
  }
}

export async function ensureDaemon(): Promise<DaemonStart> {
  const address = (await boundAddress()) ?? `http://127.0.0.1:${DEFAULT_PORT}`;
  const token = await daemonToken();
  const first = await probe(address, token);
  if (first === "up") return { address, started: false, note: null, token };
  // Something is already the daemon, and the token in `~/.config/loom` is
  // not its token. Copying the binary and starting another one would take
  // the port from it, or fail to and leave two. Stop here.
  if (first === "unauthorized") {
    return {
      address,
      started: false,
      note: "a daemon is already running, and this window does not have its token",
      token,
    };
  }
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
      const again = await probe(address, token);
      if (again === "up") return { address, started: true, note: null, token };
      // The port answered 401 after the start. That is a daemon this
      // window did not authenticate to, not one to start again.
      if (again === "unauthorized") {
        return {
          address,
          started: false,
          note: "a daemon is already running, and this window does not have its token",
          token,
        };
      }
      await new Promise((resolve) => setTimeout(resolve, 150));
    }
    return { address, started: false, note: "the daemon did not answer", token };
  } catch (e) {
    const message = e instanceof Error ? e.message : String(e);
    return { address, started: false, note: message, token };
  }
}
