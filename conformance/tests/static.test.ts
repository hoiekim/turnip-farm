import { connect } from "node:net";
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { enforceHeaderPolicy } from "../harness/header-policy";
import { startStack, type Stack } from "../harness/stack";

describe("static", () => {
  let stack: Stack;
  beforeAll(async () => {
    stack = await startStack();
  });
  afterAll(() => stack?.stop());

  test("GET / serves index.html", async () => {
    const result = await stack.anonymous().get("//");
    expect(result.status).toBe(200);
    expect(result.headers.get("content-type")).toContain("text/html");
    expect(result.text).toContain('<div id="root">');
  });

  test("GET /admin serves the SPA shell", async () => {
    const result = await stack.anonymous().get("//admin");
    expect(result.status).toBe(200);
    expect(result.headers.get("content-type")).toContain("text/html");
    expect(result.text).toContain('<div id="root">');
  });

  test("a built asset path serves the file with a detected content type", async () => {
    const index = await stack.anonymous().get("//");
    const asset = /src="(\/assets\/[^"]+\.js)"/.exec(index.text)?.[1];
    expect(asset).toBeTruthy();
    const result = await stack.anonymous().get(`//${asset!.slice(1)}`);
    expect(result.status).toBe(200);
    expect(result.headers.get("content-type")).toContain("javascript");
    expect(result.text.length).toBeGreaterThan(1000);
  });

  /** The body of a `Transfer-Encoding: chunked` answer, without its framing. */
  const dechunk = (framed: string): string => {
    let body = "";
    let at = 0;
    for (;;) {
      const lineEnd = framed.indexOf("\r\n", at);
      const size = parseInt(framed.slice(at, lineEnd), 16);
      if (!(size > 0)) return body;
      body += framed.slice(lineEnd + 2, lineEnd + 2 + size);
      at = lineEnd + 2 + size + 2;
    }
  };

  /**
   * A raw request line, bypassing fetch's URL normalization: fetch turns
   * `/../package.json` into `/package.json` before it hits the wire, so
   * the escape paths below can only be tested with the bytes as written.
   * The answer goes through the header policy like any client answer.
   */
  const rawGet = async (path: string): Promise<{ status: number; body: string }> => {
    const { port } = new URL(stack.anonymous().origin);
    const socket = connect({ host: "127.0.0.1", port: Number(port) });
    const chunks: Buffer[] = [];
    const done = new Promise<void>((resolve) => socket.on("end", resolve));
    socket.on("data", (chunk: Buffer) => chunks.push(chunk));
    socket.write(`GET ${path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n`);
    await done;
    const text = Buffer.concat(chunks).toString("utf8");
    const headEnd = text.indexOf("\r\n\r\n");
    const [statusLine, ...fields] = text.slice(0, headEnd).split("\r\n");
    const status = Number(statusLine.split(" ")[1]);
    const headers = new Headers();
    for (const field of fields) {
      const colon = field.indexOf(":");
      headers.append(field.slice(0, colon).trim(), field.slice(colon + 1).trim());
    }
    const framed = text.slice(headEnd + 4);
    const body = headers.get("transfer-encoding")?.toLowerCase() === "chunked" ? dechunk(framed) : framed;
    enforceHeaderPolicy({ method: "GET", path, status, headers, text: body, json: undefined, setCookies: headers.getSetCookie() });
    return { status, body };
  };

  test("dot-segment escapes are normalized by the HTTP layer and fall through to the SPA shell", async () => {
    // The server normalizes `..` (and `%2e%2e`) in the request target before
    // the handler sees it, so these answer exactly like /package.json: the
    // SPA shell, never the file.
    const shell = await rawGet("/package.json");
    expect(shell.status).toBe(200);
    for (const path of ["/../package.json", "/%2e%2e/package.json"]) {
      const result = await rawGet(path);
      expect(result.status).toBe(200);
      expect(result.body).toBe(shell.body);
      expect(result.body).not.toContain("turnip-farm");
    }
  });

  test("encoded-slash and NUL escapes answer 404, never a file outside build/client", async () => {
    for (const path of ["/..%2fpackage.json", "/..%00/package.json", "/..%2f..%2fpackage.json"]) {
      const result = await rawGet(path);
      expect(result.status).toBe(404);
      expect(result.body).not.toContain("turnip-farm");
    }
  });

  test("/api/* and /auth/* never fall through to the client", async () => {
    for (const path of ["//api/admin", "//auth/login"]) {
      const result = await stack.anonymous().get(path);
      expect(result.status).toBe(404);
      expect(result.json).toEqual({ error: { code: "NOT_FOUND", message: "Not found", details: {} } });
    }
  });
});
