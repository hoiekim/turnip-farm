/**
 * The server's view of the internet during a conformance run.
 *
 * The server reaches its upstreams (Apple, R2, the auth service) over
 * HTTPS at fixed host names. Rather than teach it a test-only base URL,
 * each started server gets `HTTPS_PROXY` pointing at the proxy below and
 * trusts the test certificate authority. The proxy accepts
 * `CONNECT host:443` for any host and hands the connection to one local TLS
 * server, which answers from the handlers registered per host.
 *
 * Each fake checks every request the way the real service does, and answers
 * one that breaks the service's contract the way that service would. It also
 * records it here as a contract violation; an unclaimed violation fails the
 * test (the afterEach in harness/preload.ts) and the stack's stop. A call no
 * fake models (a host or path nobody registered) is a violation too, answered
 * 502, so a server that calls something unexpected fails loudly instead of
 * reaching the real service.
 */
import net from "node:net";
import { ensureCerts } from "../certs";

export interface UpstreamRequest {
  host: string;
  method: string;
  path: string;
  /** The raw query string, without the leading `?`. */
  search: string;
  query: Record<string, string>;
  headers: Record<string, string>;
  body: string;
  /** The raw request bytes, for binary bodies (R2 PUTs carry gzip blobs). */
  bytes: Uint8Array;
  /** The body parsed as JSON, when it is JSON. */
  json: unknown;
  form: URLSearchParams;
  /** Milliseconds since the epoch when it arrived. */
  at: number;
  /** The `unordered` window it arrived in, if any. */
  unordered?: number;
}

/** A request a fake refused because the real service would have: the server broke its contract. */
export interface ContractViolation {
  host: string;
  method: string;
  path: string;
  /** The rule the request broke, as the fake states it. */
  rule: string;
}

export type UpstreamHandler = (
  request: UpstreamRequest,
) => Response | undefined | void | Promise<Response | undefined | void>;

export const jsonResponse = (status: number, body: unknown, headers: Record<string, string> = {}): Response =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json", ...headers },
  });

/** The hubs of the stacks now running. */
const liveHubs = new Set<UpstreamHub>();

/** The unclaimed violations of every running hub, forgotten as they are returned (preload.ts's afterEach). */
export const takeAllContractViolations = (): ContractViolation[] => [...liveHubs].flatMap((hub) => hub.takeViolations());

/** The failure message for `violations`. */
export const describeViolations = (violations: ContractViolation[]): string =>
  "The server broke an upstream service's contract (harness/upstreams/; claim an intended one with hub.takeViolations):\n" +
  violations.map((v) => `  - ${v.method} ${v.host}${v.path}: ${v.rule}`).join("\n");

const parseJson = (text: string): unknown => {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
};

export class UpstreamHub {
  /** Every request any upstream host received, oldest first. */
  readonly requests: UpstreamRequest[] = [];
  private readonly violations: ContractViolation[] = [];
  private readonly handlers = new Map<string, UpstreamHandler[]>();
  private readonly down = new Set<string>();
  private windows = 0;
  private openWindow: number | undefined;
  private readonly sockets = new Set<net.Socket>();
  private readonly tls: ReturnType<typeof Bun.serve>;
  private readonly proxy: net.Server;
  private proxyPort = 0;
  readonly caPath: string;

  private constructor() {
    const certs = ensureCerts();
    this.caPath = certs.caPath;
    this.tls = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      tls: { cert: Bun.file(certs.certPath), key: Bun.file(certs.keyPath) },
      fetch: (request) => this.answer(request, (request.headers.get("host") ?? "").replace(/:\d+$/, "")),
    });
    this.proxy = net.createServer((client) => this.tunnel(client));
  }

  static async start(): Promise<UpstreamHub> {
    const hub = new UpstreamHub();
    await new Promise<void>((resolve) => hub.proxy.listen(0, "127.0.0.1", resolve));
    hub.proxyPort = (hub.proxy.address() as net.AddressInfo).port;
    liveHubs.add(hub);
    return hub;
  }

  /** The value for the servers' `HTTPS_PROXY`. */
  get proxyUrl(): string {
    return `http://127.0.0.1:${this.proxyPort}`;
  }

  private tunnel(client: net.Socket): void {
    this.sockets.add(client);
    client.on("close", () => this.sockets.delete(client));
    client.on("error", () => client.destroy());
    client.once("data", (chunk: Buffer) => {
      const head = chunk.toString("latin1");
      const match = /^CONNECT ([^ :]+):(\d+) HTTP\/1\.[01]\r\n/.exec(head);
      if (!match) {
        client.end("HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
        return;
      }
      if (this.down.has(match[1])) {
        client.destroy();
        return;
      }
      const upstream = net.connect(this.tls.port!, "127.0.0.1", () => {
        client.write("HTTP/1.1 200 Connection Established\r\n\r\n");
        const rest = chunk.subarray(head.indexOf("\r\n\r\n") + 4);
        if (rest.length > 0) upstream.write(rest);
        client.pipe(upstream);
        upstream.pipe(client);
      });
      this.sockets.add(upstream);
      upstream.on("close", () => {
        this.sockets.delete(upstream);
        client.destroy();
      });
      upstream.on("error", () => client.destroy());
      client.on("close", () => upstream.destroy());
    });
  }

  /** Answers one request for `host`; also how a plain-HTTP fake (the identity provider) shares the log. */
  async answer(request: Request, host: string): Promise<Response> {
    const url = new URL(request.url);
    // Read bytes, not text: R2 PUTs carry gzip blobs, and decoding them as
    // UTF-8 would corrupt them. The recorded body is capped (below) so a
    // blob does not flood the transcript; the bytes live on for the fake.
    const bytes =
      request.method === "GET" || request.method === "HEAD"
        ? new Uint8Array(0)
        : new Uint8Array(await request.arrayBuffer());
    const body = new TextDecoder("utf-8").decode(bytes);
    const headers: Record<string, string> = {};
    request.headers.forEach((value, key) => {
      headers[key] = value;
    });
    const seen: UpstreamRequest = {
      host,
      method: request.method,
      path: url.pathname,
      search: url.search.replace(/^\?/, ""),
      query: Object.fromEntries(url.searchParams),
      headers,
      // Cap the recorded body: an ingest PUT carries a gzip blob, and the
      // transcript must stay readable. Blob bytes are asserted through the
      // fake R2's store instead.
      body: body.slice(0, 20_000),
      bytes,
      json: parseJson(body),
      form: new URLSearchParams(body),
      at: Date.now(),
      unordered: this.openWindow,
    };
    this.requests.push(seen);
    if (this.down.has(host)) return new Response(null, { status: 503 });
    for (const handler of this.handlers.get(host) ?? []) {
      const response = await handler(seen);
      if (response) return response;
    }
    this.violation(seen, "no fake models this call: the server called a host or path the suite does not expect");
    return jsonResponse(502, { error: `conformance harness: nothing answers ${seen.method} ${host}${seen.path}` });
  }

  /**
   * Records that `request` broke `rule` of the real service's contract and
   * returns `answer`, the real service's answer to it:
   * `return hub.refuse(request, "…", jsonResponse(400, …))`.
   */
  refuse(request: UpstreamRequest, rule: string, answer: Response): Response {
    this.violation(request, rule);
    return answer;
  }

  /** Records that `request` broke `rule` of the real service's contract. */
  violation(request: UpstreamRequest, rule: string): void {
    this.violations.push({ host: request.host, method: request.method, path: request.path, rule });
  }

  /**
   * Claims the violations recorded so far (those `match` accepts, or all),
   * so they no longer fail the test: for a test that makes the server break
   * a contract on purpose, and asserts that it did.
   */
  takeViolations(match: (violation: ContractViolation) => boolean = () => true): ContractViolation[] {
    const taken = this.violations.filter(match);
    for (const violation of taken) this.violations.splice(this.violations.indexOf(violation), 1);
    return taken;
  }

  /**
   * Registers a handler for `host`. The newest handler is asked first; one
   * that returns nothing passes the request on to the handlers before it, so
   * a test overrides one path and leaves the rest of a fake standing.
   * Returns the function that removes it.
   */
  on(host: string, handler: UpstreamHandler): () => void {
    const list = this.handlers.get(host) ?? [];
    list.unshift(handler);
    this.handlers.set(host, list);
    return () => {
      const at = list.indexOf(handler);
      if (at !== -1) list.splice(at, 1);
    };
  }

  /**
   * Runs `run`, marking the requests that arrive meanwhile as one window whose
   * order the transcript comparison ignores (it compares them as a set, per
   * host). For a request the server answers with upstream calls it starts at
   * once and that reach the upstream in no fixed order; every call must have
   * arrived by the time `run` resolves.
   */
  async unordered<T>(run: () => Promise<T>): Promise<T> {
    this.windows += 1;
    this.openWindow = this.windows;
    try {
      return await run();
    } finally {
      this.openWindow = undefined;
    }
  }

  /** Makes `host` unreachable (connections are dropped) until set back. */
  setDown(host: string, isDown: boolean): void {
    if (isDown) this.down.add(host);
    else this.down.delete(host);
  }

  /** The requests `host` received, optionally only those whose path starts with `pathPrefix`. */
  seen(host: string, pathPrefix = ""): UpstreamRequest[] {
    return this.requests.filter((r) => r.host === host && r.path.startsWith(pathPrefix));
  }

  /** Forgets the request log; handlers stay. */
  clearSeen(): void {
    this.requests.length = 0;
  }

  async stop(): Promise<void> {
    liveHubs.delete(this);
    for (const socket of this.sockets) socket.destroy();
    await new Promise<void>((resolve) => this.proxy.close(() => resolve()));
    await this.tls.stop(true);
  }
}
