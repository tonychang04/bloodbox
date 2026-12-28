/**
 * TypeScript client for bloodbox, self-hosted sandboxes for AI agents.
 *
 *     import { Bloodbox } from "bloodbox";
 *
 *     const sandbox = await new Bloodbox().create({ name: "demo" });
 *     console.log((await sandbox.run("python3 -c 'print(6 * 7)'")).stdout);
 *     await sandbox.delete();
 *
 * It has no dependencies. Settings come from BLOODBOX_URL and BLOODBOX_API_KEY. Don't use it in a browser,
 * because the key gives access to everything.
 */

import http, { type IncomingMessage } from "node:http";
import https from "node:https";

/** Longer than any command can take. */
const TIMEOUT_MS = 660_000;

/** The server refused a request. `code` stays the same between versions, and the message can change. */
export class BloodboxError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
  ) {
    super(message);
    this.name = "BloodboxError";
  }
}

export interface SandboxData {
  id: string;
  name: string;
  state: "starting" | "running" | "pausing" | "paused" | "stopping" | "failed";
  /** Why it failed. */
  reason: string;
  created_at: string;
  /** When its time is up. Empty means never. */
  expires_at: string;
  image: string;
  cpus: number;
  memory_mb: number;
  internet: boolean;
  allow_hosts: string[];
  secrets: { host: string; header: string }[];
  /** Whether it's paused instead of deleted when its time is up. */
  pause_on_timeout: boolean;
}

/** Everything that is left out gets the server's default. A snapshot decides the image, size and internet access. */
export interface CreateOptions {
  name?: string;
  image?: string;
  cpus?: number;
  memory_mb?: number;
  timeout_minutes?: number;
  /** Pauses it instead of deleting it when its time is up. */
  pause_on_timeout?: boolean;
  internet?: boolean;
  snapshot?: string;
  /** Turns internet access off, except for these hosts. */
  allow_hosts?: string[];
  /** Headers that are added to requests for a host, outside the sandbox. */
  secrets?: { host: string; header: string; value: string }[];
}

export interface CommandOptions {
  env?: Record<string, string>;
  cwd?: string;
}

export interface Result {
  stdout: string;
  stderr: string;
  /** `null` if the command was killed. */
  exit_code: number | null;
  timed_out: boolean;
  truncated: boolean;
}

export interface Program {
  id: number;
  command: string;
  running: boolean;
  exit_code: number | null;
}

/** Part of a program's output. Ask for `next_offset` next. */
export interface Output extends Program {
  output: string;
  offset: number;
  next_offset: number;
}

export interface FileEntry {
  name: string;
  is_dir: boolean;
  bytes: number;
}

export interface Snapshot {
  id: string;
  name: string;
  created_at: string;
  image: string;
  cpus: number;
  memory_mb: number;
  internet: boolean;
  allow_hosts: string[];
}

export interface ServerInfo {
  images: string[];
  limits: { max_sandboxes: number; cpus: number; memory_mb: number; min_free_memory_mb: number; max_saved: number };
  used: { sandboxes: number; cpus: number; memory_mb: number; saved: number };
  can_save: boolean;
  can_filter: boolean;
}

export interface Connection {
  url?: string;
  apiKey?: string;
}

/** A connection to a bloodbox server. */
export class Bloodbox {
  readonly #url: string;
  readonly #key: string;

  constructor({ url, apiKey }: Connection = {}) {
    this.#url = (url ?? process.env["BLOODBOX_URL"] ?? "http://127.0.0.1:8080").replace(/\/+$/, "");
    const key = apiKey ?? process.env["BLOODBOX_API_KEY"];
    if (!key) throw new Error("pass apiKey or set BLOODBOX_API_KEY");
    const { protocol, hostname } = new URL(this.#url);
    const local = protocol === "http:" && ["127.0.0.1", "localhost", "[::1]"].includes(hostname);
    if (protocol !== "https:" && !local) {
      throw new Error("the URL must start with https://, or the key could be read on the way");
    }
    this.#key = key;
  }

  /** Sends one request to the API. `path` starts after `/v1`. */
  async request(method: string, path: string, body?: string | Uint8Array): Promise<Uint8Array> {
    const { status, content } = await this.#send(method, path, body);
    if (status >= 200 && status < 300) return content;
    let problem: { code?: string; message?: string } = {};
    try {
      problem = JSON.parse(new TextDecoder().decode(content)) ?? {};
    } catch {
      // Something in between answered, such as a proxy.
    }
    throw new BloodboxError(status, problem.code ?? "unknown", problem.message ?? `the server answered ${status}`);
  }

  /**
   * `fetch` gives up after five minutes without an answer, but commands can take ten. This also never follows
   * redirects, which could send files or commands somewhere else.
   */
  #send(method: string, path: string, body?: string | Uint8Array): Promise<{ status: number; content: Uint8Array }> {
    const url = new URL(`${this.#url}/v1${path}`);
    const headers: Record<string, string | number> = { Authorization: `Bearer ${this.#key}` };
    if (body !== undefined) headers["Content-Length"] = Buffer.byteLength(body);
    return new Promise((resolve, reject) => {
      const answered = (response: IncomingMessage) => {
        const parts: Buffer[] = [];
        response.on("data", (part: Buffer) => parts.push(part));
        response.on("error", reject);
        response.on("end", () => resolve({ status: response.statusCode ?? 0, content: new Uint8Array(Buffer.concat(parts)) }));
      };
      const options = { method, headers, timeout: TIMEOUT_MS };
      const request =
        url.protocol === "https:"
          ? https.request(url, options, answered)
          : // Its own agent, because the default one can use a proxy, which would get the key.
            http.request(url, { ...options, agent: new http.Agent() }, answered);
      request.on("timeout", () => request.destroy(new Error("the server did not answer in time")));
      request.on("error", reject);
      request.end(body);
    });
  }

  /** Like {@link request}, but with JSON both ways. */
  async json<T>(method: string, path: string, body?: object): Promise<T> {
    const content = await this.request(method, path, body && JSON.stringify(body));
    return JSON.parse(new TextDecoder().decode(content)) as T;
  }

  /** The server's images, limits and use. */
  info(): Promise<ServerInfo> {
    return this.json("GET", "/server");
  }

  async create(options: CreateOptions = {}): Promise<Sandbox> {
    return new Sandbox(this, await this.json("POST", "/sandboxes", options));
  }

  async get(id: string): Promise<Sandbox> {
    return new Sandbox(this, await this.json("GET", `/sandboxes/${encodeURIComponent(id)}`));
  }

  /** All sandboxes, oldest first. */
  async list(): Promise<Sandbox[]> {
    return (await this.json<SandboxData[]>("GET", "/sandboxes")).map((found) => new Sandbox(this, found));
  }

  /** All snapshots, oldest first. */
  snapshots(): Promise<Snapshot[]> {
    return this.json("GET", "/snapshots");
  }

  /** Sandboxes that were made from it aren't affected. */
  async deleteSnapshot(id: string): Promise<void> {
    await this.request("DELETE", `/snapshots/${encodeURIComponent(id)}`);
  }
}

export class Sandbox {
  readonly #server: Bloodbox;
  readonly #path: string;

  constructor(
    server: Bloodbox,
    /** What the server last said about it. */
    public data: SandboxData,
  ) {
    this.#server = server;
    this.#path = `/sandboxes/${encodeURIComponent(data.id)}`;
  }

  get id(): string {
    return this.data.id;
  }

  async #update(method: string, action: string, body?: object): Promise<this> {
    this.data = await this.#server.json(method, this.#path + action, body);
    return this;
  }

  /** Reads its state again. */
  refresh(): Promise<this> {
    return this.#update("GET", "");
  }

  /** Runs a shell command and waits until it ends. A failing command isn't an error here. */
  run(command: string, options: CommandOptions & { timeout_seconds?: number } = {}): Promise<Result> {
    return this.#server.json("POST", `${this.#path}/exec`, { command, ...options });
  }

  read(path: string): Promise<Uint8Array> {
    return this.#server.request("GET", `${this.#path}/files?path=${encodeURIComponent(path)}`);
  }

  async readText(path: string): Promise<string> {
    return new TextDecoder().decode(await this.read(path));
  }

  /** Creates missing folders, and replaces an existing file. */
  async write(path: string, content: string | Uint8Array): Promise<void> {
    await this.#server.request("PUT", `${this.#path}/files?path=${encodeURIComponent(path)}`, content);
  }

  listFiles(path: string): Promise<FileEntry[]> {
    return this.#server.json("GET", `${this.#path}/files/list?path=${encodeURIComponent(path)}`);
  }

  /** Starts a program that keeps running in the background. */
  start(command: string, options: CommandOptions = {}): Promise<Program> {
    return this.#server.json("POST", `${this.#path}/processes`, { command, ...options });
  }

  programs(): Promise<Program[]> {
    return this.#server.json("GET", `${this.#path}/processes`);
  }

  /** Reads a program's output from `offset` on. If there is none yet, waits for it. */
  output(program: number, { offset = 0, waitSeconds = 0 } = {}): Promise<Output> {
    const query = `offset=${offset}&wait_seconds=${waitSeconds}`;
    return this.#server.json("GET", `${this.#path}/processes/${program}?${query}`);
  }

  /** Yields a program's output until it ends. */
  async *follow(program: number): AsyncGenerator<string> {
    for (let offset = 0; ; ) {
      const part = await this.output(program, { offset, waitSeconds: 20 });
      if (part.output) yield part.output;
      else if (!part.running) return;
      offset = part.next_offset;
    }
  }

  /** Kills a program and everything it started. */
  stop(program: number): Promise<Program> {
    return this.#server.json("DELETE", `${this.#path}/processes/${program}`);
  }

  /** Returns a secret link to a web server in the sandbox. Anyone with the link can open it. */
  async share(port: number): Promise<string> {
    return (await this.#server.json<{ url: string }>("POST", `${this.#path}/ports`, { port })).url;
  }

  async unshare(port: number): Promise<void> {
    await this.#server.request("DELETE", `${this.#path}/ports/${port}`);
  }

  /** Keeps it for at least this long from now. */
  extend(minutes: number): Promise<this> {
    return this.#update("POST", "/extend", { timeout_minutes: minutes });
  }

  /** Saves it with its memory, and frees its CPUs and memory. */
  pause(): Promise<this> {
    return this.#update("POST", "/pause");
  }

  /** Continues it where it stopped. */
  resume(minutes?: number): Promise<this> {
    return this.#update("POST", "/resume", minutes === undefined ? {} : { timeout_minutes: minutes });
  }

  /** Copies it, with its files and running programs. Makes all copies or none. */
  async fork(options: { count?: number; name?: string; timeout_minutes?: number } = {}): Promise<Sandbox[]> {
    const made = await this.#server.json<SandboxData[]>("POST", `${this.#path}/fork`, options);
    return made.map((copy) => new Sandbox(this.#server, copy));
  }

  /** Saves a copy. New sandboxes can start from it. */
  snapshot(name = ""): Promise<Snapshot> {
    return this.#server.json("POST", `${this.#path}/snapshot`, { name });
  }

  /** Deletes it with its files. Works even if it's already gone. */
  async delete(): Promise<void> {
    await this.#server.request("DELETE", this.#path);
  }
}
