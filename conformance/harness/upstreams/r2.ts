/**
 * A fake R2, served two ways over one shared in-memory store:
 *
 * - On the hub (CONNECT proxy), at both R2 hosts: the virtual-host style
 *   the presigned URLs use (`<bucket>.<account>.r2.cloudflarestorage.com`)
 *   and the path style the ingest store's header-signed requests use
 *   (`<account>.r2.cloudflarestorage.com/<bucket>/<key>`).
 * - On plain HTTP on 127.0.0.1:0, for test-side uploads and downloads:
 *   the test rewrites a presigned URL's origin to this endpoint (the test
 *   process deliberately runs with no proxy, so it cannot reach the hub's
 *   TLS server). The fake does not verify the presigned query signature
 *   on the test PUT — the signature is asserted structurally in the
 *   `POST /api/sources` response test — but it stores the checksum
 *   header, so the ingest checksum re-verification runs.
 *
 * Every request the server sends is checked against R2's S3 API contract
 * before the fake acts on it (and before a `failNext`): SigV4 is verified
 * the way R2 verifies it, recomputing the canonical request per
 * src/server/src/r2/presign.rs and src/server/src/ingest/store.rs with the
 * known test credentials, along with the parameters and headers S3 requires.
 * One that breaks a rule gets S3's error document (R2 answers with S3's
 * error codes) and is recorded on the hub as a contract violation, which
 * fails the test. A call this fake does not model (another method, a list
 * that is not ListObjectsV2) is left to the hub, which records it too.
 */
import { createHash, createHmac } from "node:crypto";
import { R2_ACCESS_KEY_ID, R2_BUCKET, R2_ACCOUNT_ID, R2_PATH_HOST, R2_SECRET_ACCESS_KEY, R2_VIRTUAL_HOST } from "../config";
import type { UpstreamHub, UpstreamRequest } from "./hub";

export interface StoredObject {
  body: Buffer;
  /** Base64 SHA-256 the object was stored with, when it carries one. */
  checksumSha256: string | null;
  contentType: string;
}

const SERVICE = "s3";
/** R2's region is `auto`; `us-east-1` and the empty string are its aliases for it. */
const REGIONS = ["auto", "us-east-1", ""];
/** S3's limit on clock skew for a header-signed request. */
const MAX_SKEW_MS = 15 * 60 * 1000;
const EMPTY_SHA256 = createHash("sha256").digest("hex");

const sha256Hex = (data: string | Uint8Array): string => createHash("sha256").update(data).digest("hex");
const hmacSha256 = (key: Buffer | string, data: string): Buffer => createHmac("sha256", key).update(data, "utf8").digest();

const signingKey = (dateStamp: string, region: string): Buffer => {
  const kDate = hmacSha256(`AWS4${R2_SECRET_ACCESS_KEY}`, dateStamp);
  const kRegion = hmacSha256(kDate, region);
  const kService = hmacSha256(kRegion, SERVICE);
  return hmacSha256(kService, "aws4_request");
};

/** `yyyyMMdd'T'HHmmss'Z'` as milliseconds, or NaN. */
const parseAmzDate = (value: string): number => {
  const m = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})Z$/.exec(value);
  return m ? Date.UTC(+m[1]!, +m[2]! - 1, +m[3]!, +m[4]!, +m[5]!, +m[6]!) : NaN;
};

/** S3's error document. */
export const s3Error = (status: number, code: string, message: string): Response =>
  new Response(`<?xml version="1.0" encoding="UTF-8"?>\n<Error><Code>${code}</Code><Message>${message}</Message></Error>`, {
    status,
    headers: { "Content-Type": "application/xml" },
  });

/** A broken rule: what the violation says, and S3's answer. */
interface Broken {
  rule: string;
  answer: Response;
}
const broken = (rule: string, status: number, code: string, message: string): Broken => ({ rule, answer: s3Error(status, code, message) });

const SIGNATURE_MISMATCH = "The request signature we calculated does not match the signature you provided. Check your key and signing method.";
const UNSIGNED_HEADERS = "There were headers present in the request which were not signed";

/**
 * The credential scope `<key id>/<yyyyMMdd>/<region>/s3/aws4_request`, checked
 * against the request date: the region and date it names, or what is wrong.
 */
const checkCredential = (credential: string, amzDate: string, malformed: (why: string) => Broken): Broken | { region: string; scope: string } => {
  const parts = credential.split("/");
  if (parts.length !== 5 || parts[3] !== SERVICE || parts[4] !== "aws4_request") {
    return malformed(`the credential ${JSON.stringify(credential)} is not <key id>/<date>/<region>/s3/aws4_request`);
  }
  const [keyId, date, region] = parts as [string, string, string];
  if (keyId !== R2_ACCESS_KEY_ID) {
    return broken(`the access key id ${JSON.stringify(keyId)} is not the bucket's`, 403, "InvalidAccessKeyId", "The AWS Access Key Id you provided does not exist in our records.");
  }
  if (date !== amzDate.slice(0, 8)) return malformed(`the credential's date ${date} is not the request's (${amzDate.slice(0, 8)})`);
  if (!REGIONS.includes(region)) return malformed(`the region ${JSON.stringify(region)} is not R2's (auto)`);
  return { region, scope: parts.slice(1).join("/") };
};

/** Every `x-amz-*` header and `host` must be signed (SigV4). */
const unsignedHeader = (request: UpstreamRequest, signed: string[]): string | undefined =>
  ["host", ...Object.keys(request.headers).filter((name) => name.startsWith("x-amz-"))].find((name) => !signed.includes(name));

/** The canonical headers for `names`: a signed header the request lacks signs as empty, and fails the signature. */
const canonicalHeaders = (request: UpstreamRequest, names: string[]): string =>
  names.map((name) => `${name}:${(name === "host" ? request.host : (request.headers[name] ?? "")).trim()}\n`).join("");

/** S3's URI encoding: everything but the unreserved characters. */
const uriEncode = (value: string): string =>
  encodeURIComponent(value).replace(/[!'()*]/g, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`);

/** The canonical query string: each name and value URI-encoded, sorted by name. */
const canonicalQuery = (params: URLSearchParams, leaveOut?: string): string =>
  [...params.entries()]
    .filter(([name]) => name !== leaveOut)
    .map(([name, value]) => [uriEncode(name), uriEncode(value)] as const)
    .sort(([a, x], [b, y]) => (a < b ? -1 : a > b ? 1 : x < y ? -1 : x > y ? 1 : 0))
    .map(([name, value]) => `${name}=${value}`)
    .join("&");

const stringToSign = (amzDate: string, scope: string, canonicalRequest: string): string =>
  ["AWS4-HMAC-SHA256", amzDate, scope, sha256Hex(canonicalRequest)].join("\n");

/**
 * A presigned request (query authentication, presign.rs): every X-Amz-*
 * parameter, the algorithm, a credential for this bucket's key, an expiry of
 * at most a week that has not passed, `host` signed, and the signature.
 */
const presignedContract = (request: UpstreamRequest): Broken | undefined => {
  const params = new URLSearchParams(request.search);
  const names = ["X-Amz-Algorithm", "X-Amz-Credential", "X-Amz-Date", "X-Amz-Expires", "X-Amz-SignedHeaders", "X-Amz-Signature"];
  const missing = names.filter((name) => !params.has(name));
  // No query authentication at all is an anonymous request, which a private bucket refuses.
  if (missing.length === names.length) return broken("the request carries no X-Amz-* query authentication", 403, "AccessDenied", "Access Denied");
  const queryError = (rule: string, message: string) => broken(rule, 400, "AuthorizationQueryParametersError", message);
  if (missing.length > 0) {
    return queryError(
      `the presigned request lacks ${missing.join(", ")}`,
      "Query-string authentication version 4 requires the X-Amz-Algorithm, X-Amz-Credential, X-Amz-Signature, X-Amz-Date, X-Amz-SignedHeaders, and X-Amz-Expires parameters.",
    );
  }
  const get = (name: string) => params.get(name)!;
  if (get("X-Amz-Algorithm") !== "AWS4-HMAC-SHA256") {
    return queryError(`X-Amz-Algorithm is ${JSON.stringify(get("X-Amz-Algorithm"))}`, 'X-Amz-Algorithm only supports "AWS4-HMAC-SHA256"');
  }
  const amzDate = get("X-Amz-Date");
  const date = parseAmzDate(amzDate);
  if (Number.isNaN(date)) {
    return queryError(`X-Amz-Date ${JSON.stringify(amzDate)} is not yyyyMMddTHHmmssZ`, "X-Amz-Date must be in the ISO8601 Long Format \"yyyyMMdd'T'HHmmss'Z'\"");
  }
  const expires = get("X-Amz-Expires");
  if (!/^\d+$/.test(expires) || Number(expires) < 1 || Number(expires) > 604_800) {
    return queryError(`X-Amz-Expires ${JSON.stringify(expires)} is not 1 to 604800 seconds`, "X-Amz-Expires must be less than a week (in seconds) that is 604800");
  }
  const credential = checkCredential(get("X-Amz-Credential"), amzDate, (why) =>
    queryError(why, "Error parsing the X-Amz-Credential parameter; the Credential is mal-formed; expecting \"<YOUR-AKID>/YYYYMMDD/REGION/SERVICE/aws4_request\"."),
  );
  if ("answer" in credential) return credential;
  if (Date.now() > date + Number(expires) * 1000) {
    return broken(`the presigned URL expired (X-Amz-Date ${amzDate}, X-Amz-Expires ${expires})`, 403, "AccessDenied", "Request has expired");
  }
  const signed = get("X-Amz-SignedHeaders").split(";");
  const unsigned = unsignedHeader(request, signed);
  if (unsigned) return broken(`${unsigned} is not among X-Amz-SignedHeaders`, 403, "AccessDenied", UNSIGNED_HEADERS);
  const query = canonicalQuery(params, "X-Amz-Signature");
  const canonicalRequest = [request.method, request.path, query, canonicalHeaders(request, signed), signed.join(";"), "UNSIGNED-PAYLOAD"].join("\n");
  const expected = hmacSha256(signingKey(amzDate.slice(0, 8), credential.region), stringToSign(amzDate, credential.scope, canonicalRequest)).toString("hex");
  if (expected !== get("X-Amz-Signature")) return broken("X-Amz-Signature does not match the request", 403, "SignatureDoesNotMatch", SIGNATURE_MISMATCH);
  return undefined;
};

/**
 * A header-signed request (store.rs): an Authorization header for this
 * bucket's key, x-amz-date within 15 minutes of now, x-amz-content-sha256
 * matching the body, `host` and every x-amz-* header signed, the signature,
 * and on a PUT a Content-Length that matches the body and a matching
 * x-amz-checksum-sha256 when one is sent.
 */
const headerSignedContract = (request: UpstreamRequest): Broken | undefined => {
  const authorization = request.headers["authorization"];
  if (authorization === undefined) return broken("the request carries no Authorization header", 403, "AccessDenied", "Access Denied");
  const match = /^AWS4-HMAC-SHA256 Credential=([^,]+), ?SignedHeaders=([^,]+), ?Signature=([0-9a-f]{64})$/.exec(authorization);
  const malformed = (why: string) => broken(why, 400, "AuthorizationHeaderMalformed", "The authorization header is malformed.");
  if (!match) return malformed(`the Authorization header ${JSON.stringify(authorization)} is not AWS4-HMAC-SHA256 Credential=…, SignedHeaders=…, Signature=…`);
  const [, credentialValue, signedValue, signature] = match as unknown as [string, string, string, string];
  const amzDate = request.headers["x-amz-date"];
  const date = parseAmzDate(amzDate ?? "");
  if (Number.isNaN(date)) {
    return broken(`x-amz-date is ${amzDate === undefined ? "missing" : JSON.stringify(amzDate)}`, 403, "AccessDenied", "AWS authentication requires a valid Date or x-amz-date header");
  }
  const credential = checkCredential(credentialValue, amzDate!, malformed);
  if ("answer" in credential) return credential;
  if (Math.abs(Date.now() - date) > MAX_SKEW_MS) {
    return broken(`x-amz-date ${amzDate} is more than 15 minutes from now`, 403, "RequestTimeTooSkewed", "The difference between the request time and the current time is too large.");
  }
  const payloadHash = request.headers["x-amz-content-sha256"];
  if (payloadHash === undefined) {
    return broken("x-amz-content-sha256 is missing", 400, "InvalidRequest", "Missing required header for this request: x-amz-content-sha256");
  }
  const signed = signedValue.split(";");
  const unsigned = unsignedHeader(request, signed);
  if (unsigned) return broken(`${unsigned} is not among SignedHeaders`, 403, "AccessDenied", UNSIGNED_HEADERS);
  const query = canonicalQuery(new URLSearchParams(request.search));
  const canonicalRequest = [request.method, request.path, query, canonicalHeaders(request, signed), signedValue, payloadHash].join("\n");
  const expected = hmacSha256(signingKey(amzDate!.slice(0, 8), credential.region), stringToSign(amzDate!, credential.scope, canonicalRequest)).toString("hex");
  if (expected !== signature) {
    const absent = signed.filter((name) => name !== "host" && request.headers[name] === undefined);
    const why = absent.length > 0 ? `the signed header ${absent.join(", ")} is missing` : "the Authorization signature does not match the request";
    return broken(why, 403, "SignatureDoesNotMatch", SIGNATURE_MISMATCH);
  }
  if (payloadHash !== "UNSIGNED-PAYLOAD" && payloadHash !== sha256Hex(request.bytes)) {
    return broken("x-amz-content-sha256 is not the SHA-256 of the body", 400, "XAmzContentSHA256Mismatch", "The provided 'x-amz-content-sha256' header does not match what was computed.");
  }
  if (request.method === "PUT") {
    const length = request.headers["content-length"];
    if (length === undefined) return broken("a PUT needs Content-Length", 411, "MissingContentLength", "You must provide the Content-Length HTTP header.");
    if (Number(length) !== request.bytes.length) {
      return broken(`Content-Length ${length} is not the body's ${request.bytes.length} bytes`, 400, "IncompleteBody", "You did not provide the number of bytes specified by the Content-Length HTTP header.");
    }
    const checksum = request.headers["x-amz-checksum-sha256"];
    if (checksum !== undefined && checksum !== createHash("sha256").update(request.bytes).digest("base64")) {
      return broken("x-amz-checksum-sha256 is not the SHA-256 of the body", 400, "BadDigest", "The SHA256 you specified did not match the calculated checksum.");
    }
  }
  return undefined;
};

export type R2Operation = "GET" | "PUT" | "DELETE" | "LIST";

export class FakeR2 {
  private readonly store = new Map<string, StoredObject>();
  private readonly lies = new Map<string, number>();
  private readonly failNextMap = new Map<R2Operation, number>();
  private readonly gateMap = new Map<string, () => Promise<void>>();
  private server: ReturnType<typeof Bun.serve>;
  readonly port: number;

  constructor(private readonly hub: UpstreamHub) {
    hub.on(R2_VIRTUAL_HOST, (request) => this.handleVirtual(request));
    hub.on(R2_PATH_HOST, (request) => this.handlePath(request));
    // Plain-HTTP endpoint for test-side uploads/downloads, same store.
    this.server = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      fetch: (request) => this.handleLocal(request),
    });
    this.port = this.server.port!;
  }

  /** The origin a test rewrites presigned URLs to. */
  get localOrigin(): string {
    return `http://127.0.0.1:${this.port}`;
  }

  /** Rewrites a presigned URL's origin to the local endpoint, keeping path + query. */
  localUrl(url: string): string {
    const parsed = new URL(url);
    parsed.protocol = "http:";
    parsed.host = `127.0.0.1:${this.port}`;
    return parsed.toString();
  }

  /** The object at `key`, or undefined. Tests assert blob bytes through this, not the request log. */
  get(key: string): StoredObject | undefined {
    return this.store.get(key);
  }

  /** Every key in the store, sorted. */
  keys(): string[] {
    return [...this.store.keys()].sort();
  }

  put(key: string, body: Buffer, checksumSha256: string | null = null, contentType = "application/octet-stream"): void {
    this.store.set(key, { body, checksumSha256, contentType });
  }

  delete(key: string): void {
    this.store.delete(key);
  }

  clear(): void {
    this.store.clear();
  }

  /** Answer the next `operation` on either R2 host with `status` (one-shot). */
  failNext(operation: R2Operation, status: number): void {
    this.failNextMap.set(operation, status);
  }

  private takeFail(operation: R2Operation): number | undefined {
    const status = this.failNextMap.get(operation);
    if (status !== undefined) this.failNextMap.delete(operation);
    return status;
  }

  /**
   * Make the fake answer a GET for `key` with `declaredBytes` of zero bytes
   * instead of the stored body (the BLOB_TOO_LARGE trick): the farm counts
   * the bytes as they pass and rejects past 64 MiB without the test moving
   * a real 64 MiB blob into the store. No Content-Length is set — Bun.serve
   * rewrites it to the actual body length, so a fake cannot lie about the
   * declared length through it; the header-check branch
   * (`check_declared_length` in src/server/src/r2/client.rs) is
   * unit-level, and this exercises the counted-bytes branch.
   */
  lieAboutLength(key: string, declaredBytes: number): void {
    this.lies.set(key, declaredBytes);
  }

  /**
   * Hold GETs for `key` until the returned release function runs (blob
   * verification slot tests). Each held GET waits on its own gate.
   */
  gateGet(key: string): () => void {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    this.gateMap.set(key, () => gate);
    return () => {
      this.gateMap.delete(key);
      release();
    };
  }

  private listXml(prefix: string, maxKeys: number, continuation?: string): string {
    const keys = this.keys().filter((k) => k.startsWith(prefix));
    const start = continuation ? Number(continuation) : 0;
    const page = keys.slice(start, start + maxKeys);
    const truncated = start + page.length < keys.length;
    const next = truncated ? String(start + page.length) : "";
    return [
      `<?xml version="1.0" encoding="UTF-8"?>`,
      `<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">`,
      `<Name>${R2_BUCKET}</Name><Prefix>${prefix}</Prefix><MaxKeys>${maxKeys}</MaxKeys>`,
      `<IsTruncated>${truncated}</IsTruncated>`,
      ...page.map((k) => `<Contents><Key>${k}</Key></Contents>`),
      ...(truncated ? [`<NextContinuationToken>${next}</NextContinuationToken>`] : []),
      `</ListBucketResult>`,
    ].join("");
  }

  private getResponse(key: string): Response {
    const object = this.store.get(key);
    if (!object) return new Response(null, { status: 404 });
    const headers: Record<string, string> = { "Content-Type": object.contentType };
    if (object.checksumSha256) headers["x-amz-checksum-sha256"] = object.checksumSha256;
    const lie = this.lies.get(key);
    if (lie !== undefined) {
      // Stream `lie` zero bytes: the farm's counted-bytes cap rejects past
      // 64 MiB. Chunked, so no Content-Length is asserted (see lieAboutLength).
      const chunk = new Uint8Array(1024 * 1024);
      let remaining = lie;
      const stream = new ReadableStream({
        pull(controller) {
          if (remaining <= 0) {
            controller.close();
            return;
          }
          const n = Math.min(chunk.byteLength, remaining);
          controller.enqueue(chunk.subarray(0, n));
          remaining -= n;
        },
      });
      return new Response(stream, { status: 200, headers });
    }
    return new Response(object.body as unknown as Uint8Array<ArrayBuffer>, { status: 200, headers });
  }

  /** Records a broken rule on the hub and answers S3's error. */
  private refuse(request: UpstreamRequest, problem: Broken): Response {
    return this.hub.refuse(request, `R2: ${problem.rule}`, problem.answer);
  }

  /** The virtual-host style: presigned GET and DELETE of one object. */
  private async handleVirtual(request: UpstreamRequest): Promise<Response | undefined> {
    if (request.method !== "GET" && request.method !== "DELETE") return undefined;
    const problem = presignedContract(request);
    if (problem) return this.refuse(request, problem);
    const key = decodeURIComponent(request.path.slice(1));
    const fail = this.takeFail(request.method);
    if (fail !== undefined) return new Response(null, { status: fail });
    if (request.method === "GET") {
      const gate = this.gateMap.get(key);
      if (gate) await gate();
      return this.getResponse(key);
    }
    // DeleteObject answers 204, whether or not the key existed.
    this.store.delete(key);
    return new Response(null, { status: 204 });
  }

  /** The path style: header-signed GET, PUT and DELETE of one object, and ListObjectsV2 of the bucket. */
  private async handlePath(request: UpstreamRequest): Promise<Response | undefined> {
    const bucket = request.path.split("/")[1] ?? "";
    if (bucket === "") return undefined;
    const list = request.path === `/${bucket}` || request.path === `/${bucket}/`;
    const query = new URLSearchParams(request.search);
    const modelled = list ? request.method === "GET" && query.get("list-type") === "2" : ["GET", "PUT", "DELETE"].includes(request.method);
    if (!modelled) return undefined;
    const problem = headerSignedContract(request);
    if (problem) return this.refuse(request, problem);
    if (bucket !== R2_BUCKET) {
      return this.refuse(request, broken(`the bucket ${JSON.stringify(bucket)} is not ${R2_BUCKET}`, 404, "NoSuchBucket", "The specified bucket does not exist."));
    }
    if (list) {
      const maxKeys = query.get("max-keys") ?? "1000";
      if (!/^\d+$/.test(maxKeys)) {
        return this.refuse(request, broken(`max-keys ${JSON.stringify(maxKeys)} is not a whole number`, 400, "InvalidArgument", "Provided max-keys not an integer or within integer range"));
      }
      const fail = this.takeFail("LIST");
      if (fail !== undefined) return new Response(null, { status: fail });
      return new Response(this.listXml(query.get("prefix") ?? "", Math.min(Number(maxKeys), 1000), query.get("continuation-token") ?? undefined), {
        headers: { "Content-Type": "application/xml" },
      });
    }
    const key = decodeURIComponent(request.path.slice(`/${R2_BUCKET}/`.length));
    const fail = this.takeFail(request.method as R2Operation);
    if (fail !== undefined) return new Response(null, { status: fail });
    if (request.method === "GET") {
      const gate = this.gateMap.get(key);
      if (gate) await gate();
      return this.getResponse(key);
    }
    if (request.method === "PUT") {
      this.store.set(key, {
        body: Buffer.from(request.bytes),
        checksumSha256: request.headers["x-amz-checksum-sha256"] ?? null,
        contentType: request.headers["content-type"] ?? "application/octet-stream",
      });
      return new Response(null, { status: 200 });
    }
    this.store.delete(key);
    return new Response(null, { status: 204 });
  }

  private async handleLocal(request: Request): Promise<Response> {
    const url = new URL(request.url);
    const key = decodeURIComponent(url.pathname.slice(1));
    if (request.method === "PUT") {
      const bytes = new Uint8Array(await request.arrayBuffer());
      const checksum = request.headers.get("x-amz-checksum-sha256") ?? request.headers.get("Content-MD5") ?? null;
      this.store.set(key, {
        body: Buffer.from(bytes),
        checksumSha256: checksum,
        contentType: request.headers.get("content-type") ?? "application/octet-stream",
      });
      return new Response(null, { status: 200 });
    }
    if (request.method === "GET") return this.getResponse(key);
    if (request.method === "DELETE") {
      this.store.delete(key);
      return new Response(null, { status: 200 });
    }
    return new Response(null, { status: 404 });
  }

  stop(): void {
    this.server.stop(true);
  }
}
