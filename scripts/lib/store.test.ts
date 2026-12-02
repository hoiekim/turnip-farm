// Pure unit tests (no network): the fetch is stubbed and the clock is
// frozen, so the SigV4 signer executes under test.
//
// The expected signature below is recomputed in this file from the SigV4
// spec (canonical request + HMAC key chain via node:crypto), independently
// of the store's WebCrypto implementation — a canonicalization slip in
// either one fails the comparison. The golden value pins the result
// against regressions.

import { createHash, createHmac } from "node:crypto";
import { describe, expect, test } from "bun:test";
import { R2BlobStore } from "./store";

const CFG = {
  accountId: "123456789012",
  accessKeyId: "test-access-key-id",
  secretAccessKey: "test-secret-access-key",
  bucket: "turnip-farm",
};
// Synthetic credentials (never live).
const NOW = new Date("2026-10-28T12:00:00.000Z");
const HOST = `${CFG.accountId}.r2.cloudflarestorage.com`;

function sha256Hex(data: string | Uint8Array): string {
  return createHash("sha256").update(data).digest("hex");
}

function hmacSha256(key: Buffer | string, data: string): Buffer {
  return createHmac("sha256", key).update(data, "utf8").digest();
}

function amzDateStrings(now: Date): { amzDate: string; dateStamp: string } {
  const p = (n: number) => String(n).padStart(2, "0");
  const dateStamp = `${now.getUTCFullYear()}${p(now.getUTCMonth() + 1)}${p(now.getUTCDate())}`;
  return {
    dateStamp,
    amzDate: `${dateStamp}T${p(now.getUTCHours())}${p(now.getUTCMinutes())}${p(now.getUTCSeconds())}Z`,
  };
}

// Independent SigV4 header-signature computation, from the spec: build the
// canonical request, hash it, derive the signing key, sign the string to
// sign. Deliberately written without reusing any store helper.
function expectedAuthorization(
  method: string,
  path: string,
  query: Record<string, string>,
  headers: Record<string, string>,
  payloadHash: string,
  now: Date,
): string {
  const { amzDate, dateStamp } = amzDateStrings(now);
  const canonicalQuery = Object.keys(query)
    .sort()
    .map((n) => `${encodeURIComponent(n)}=${encodeURIComponent(query[n]!)}`)
    .join("&");
  const signedNames = Object.keys(headers)
    .map((n) => n.toLowerCase())
    .sort();
  const canonicalHeaders = signedNames.map((n) => `${n}:${headers[n]!.trim()}\n`).join("");
  const canonicalRequest = [
    method,
    path,
    canonicalQuery,
    canonicalHeaders,
    signedNames.join(";"),
    payloadHash,
  ].join("\n");
  const scope = `${dateStamp}/auto/s3/aws4_request`;
  const stringToSign = ["AWS4-HMAC-SHA256", amzDate, scope, sha256Hex(canonicalRequest)].join("\n");
  let key: Buffer | string = `AWS4${CFG.secretAccessKey}`;
  for (const part of [dateStamp, "auto", "s3", "aws4_request"]) key = hmacSha256(key, part);
  const signature = hmacSha256(key, stringToSign).toString("hex");
  return `AWS4-HMAC-SHA256 Credential=${CFG.accessKeyId}/${scope}, SignedHeaders=${signedNames.join(";")}, Signature=${signature}`;
}

interface CapturedCall {
  url: string;
  init: { method?: string; headers?: Record<string, string>; body?: unknown };
}

function capturingFetch(
  respond: (call: CapturedCall, index: number) => Response,
): { fetch: typeof fetch; calls: CapturedCall[] } {
  const calls: CapturedCall[] = [];
  const fetchFn = (async (url: unknown, init?: Record<string, unknown>) => {
    const call: CapturedCall = { url: String(url), init: (init ?? {}) as CapturedCall["init"] };
    calls.push(call);
    return respond(call, calls.length - 1);
  }) as unknown as typeof fetch;
  return { fetch: fetchFn, calls };
}

const EMPTY_HASH = sha256Hex(new Uint8Array(0));

describe("R2BlobStore signing", () => {
  test("DELETE signs the canonical request for a fixed date", async () => {
    const { fetch, calls } = capturingFetch(() => new Response(null, { status: 204 }));
    const store = new R2BlobStore(CFG, { fetch, now: () => NOW });
    await store.delete("segments/abcd.tks1.gz");

    expect(calls).toHaveLength(1);
    const call = calls[0]!;
    expect(call.url).toBe(`https://${HOST}/turnip-farm/segments/abcd.tks1.gz`);
    expect(call.init.method).toBe("DELETE");
    const headers = call.init.headers!;
    expect(headers["x-amz-date"]).toBe("20261028T120000Z");
    expect(headers["x-amz-content-sha256"]).toBe(EMPTY_HASH);
    const expected = expectedAuthorization(
      "DELETE",
      "/turnip-farm/segments/abcd.tks1.gz",
      {},
      { host: HOST, "x-amz-content-sha256": EMPTY_HASH, "x-amz-date": "20261028T120000Z" },
      EMPTY_HASH,
      NOW,
    );
    expect(headers["authorization"]).toBe(expected);
  });

  test("LIST signs the canonical query for a fixed date", async () => {
    const { fetch, calls } = capturingFetch(
      () => new Response("<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>", { status: 200 }),
    );
    const store = new R2BlobStore(CFG, { fetch, now: () => NOW });
    for await (const _page of store.listPages("segments/")) {
      // consume
    }

    expect(calls).toHaveLength(1);
    const call = calls[0]!;
    expect(call.url).toBe(`https://${HOST}/turnip-farm?list-type=2&max-keys=1000&prefix=segments%2F`);
    expect(call.init.method).toBe("GET");
    expect(call.init.headers!["authorization"]).toBe(
      expectedAuthorization(
        "GET",
        "/turnip-farm",
        { "list-type": "2", prefix: "segments/", "max-keys": "1000" },
        { host: HOST, "x-amz-content-sha256": EMPTY_HASH, "x-amz-date": "20261028T120000Z" },
        EMPTY_HASH,
        NOW,
      ),
    );
  });

  test("signature is stable for fixed inputs (regression pin)", async () => {
    const { fetch, calls } = capturingFetch(() => new Response(null, { status: 404 }));
    const store = new R2BlobStore(CFG, { fetch, now: () => NOW });
    await expect(store.delete("poses/abcd.tkp1.gz")).resolves.toBeUndefined();
    const auth = calls[0]!.init.headers!["authorization"]!;
    expect(auth).toMatch(/Signature=([0-9a-f]{64})$/);
    expect(auth.split("Signature=")[1]).toBe(
      "28e18b75d23996de7b8affada510c3958e52c421c6b518a7db8539fd2f1aa25d",
    );
  });

  test("path segments are encoded and slashes stay separators", async () => {
    const { fetch, calls } = capturingFetch(() => new Response(null, { status: 404 }));
    const store = new R2BlobStore(CFG, { fetch, now: () => NOW });
    await store.delete("sp ace/uni-é/file+name?.bin");
    await store.delete("a~b/c.d");

    expect(calls[0]!.url).toBe(`https://${HOST}/turnip-farm/sp%20ace/uni-%C3%A9/file%2Bname%3F.bin`);
    expect(calls[1]!.url).toBe(`https://${HOST}/turnip-farm/a~b/c.d`);
  });

  test("DELETE resolves on 404 and throws R2Error on failure", async () => {
    const { fetch, calls } = capturingFetch((_, i) =>
      i === 0 ? new Response(null, { status: 404 }) : new Response("nope", { status: 500 }),
    );
    const store = new R2BlobStore(CFG, { fetch, now: () => NOW });
    await expect(store.delete("poses/gone.tkp1.gz")).resolves.toBeUndefined();
    await expect(store.delete("poses/bad.tkp1.gz")).rejects.toThrow(/R2 DELETE failed: HTTP 500/);
    expect(calls[0]!.init.method).toBe("DELETE");
    expect(calls[1]!.init.method).toBe("DELETE");
  });
});

describe("R2BlobStore.listPages", () => {
  const pageXml = (keys: string[], truncated: boolean, token?: string): string =>
    `<ListBucketResult>${keys.map((k) => `<Contents><Key>${k}</Key></Contents>`).join("")}` +
    `<IsTruncated>${truncated}</IsTruncated>` +
    (token ? `<NextContinuationToken>${token}</NextContinuationToken>` : "") +
    `</ListBucketResult>`;

  test("yields one page at a time and follows the continuation token", async () => {
    const urls: string[] = [];
    const fetchStub = (async (url: unknown) => {
      urls.push(String(url));
      const second = String(url).includes("continuation-token");
      return new Response(
        second
          ? pageXml(["staging/c"], false)
          : pageXml(["staging/a", "staging/b"], true, "tok-2"),
        { status: 200 },
      );
    }) as unknown as typeof fetch;
    const store = new R2BlobStore(CFG, { fetch: fetchStub });

    const pages: string[][] = [];
    for await (const page of store.listPages("staging/")) pages.push(page);

    expect(pages).toEqual([["staging/a", "staging/b"], ["staging/c"]]);
    expect(urls).toHaveLength(2);
    expect(urls[1]).toContain("continuation-token=tok-2");
  });

  test("stops fetching once the consumer stops iterating", async () => {
    let calls = 0;
    const fetchStub = (async () => {
      calls++;
      return new Response(pageXml(["staging/a"], true, "tok-2"), { status: 200 });
    }) as unknown as typeof fetch;
    const store = new R2BlobStore(CFG, { fetch: fetchStub });

    for await (const _page of store.listPages("staging/")) break;

    expect(calls).toBe(1);
  });

  test("a failed listing page throws R2Error", async () => {
    const { fetch } = capturingFetch(() => new Response(null, { status: 500 }));
    const store = new R2BlobStore(CFG, { fetch });
    await expect(
      (async () => {
        for await (const _page of store.listPages("staging/")) {
          // consume
        }
      })(),
    ).rejects.toThrow(/R2 LIST failed: HTTP 500/);
  });
});
