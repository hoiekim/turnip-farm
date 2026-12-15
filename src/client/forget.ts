// The /forget-me page's logic, kept out of the component so it can be
// tested: which phone the visitor is on, the deletion request, and what
// each answer means (BACKEND_DESIGN.md §1.2.32, §7.3).

export type Platform = "ios" | "android" | "other";
export type Provider = "apple" | "google";
export type Period = "day" | "week" | "month" | "all";
export type Choice = { delete: "account" } | { delete: "contributions"; period: Period };

/** GET /api/auth/web: the client IDs the page signs in with, null when off. */
export interface WebConfig {
  apple_client_id: string | null;
  google_client_id: string | null;
}

export const APP_STORE_URL = "https://apps.apple.com/us/app/turnip-trick-editor/id6808119173";
export const PLAY_STORE_URL = "https://play.google.com/store/apps/details?id=com.hoiekim.turnip";
export const SUPPORT_EMAIL = "turnip@hoie.kim";

export const PERIOD_LABELS: Record<Period, string> = {
  day: "the last day",
  week: "the last week",
  month: "the last month",
  all: "all time",
};

export const PROVIDER_NAMES: Record<Provider, string> = { apple: "Apple", google: "Google" };
const ACCOUNT_NAMES: Record<Provider, string> = { apple: "Apple ID", google: "Google account" };

/**
 * The visitor's phone, from the user agent. iPadOS asks for desktop sites
 * as a Mac, so a "Macintosh" with a touch screen is an iPad.
 */
export function platformOf(userAgent: string, maxTouchPoints = 0): Platform {
  if (/iPhone|iPad|iPod/.test(userAgent)) return "ios";
  if (/Macintosh/.test(userAgent) && maxTouchPoints > 1) return "ios";
  if (/Android/.test(userAgent)) return "android";
  return "other";
}

/** The providers to offer, the visitor's own phone's first. */
export function providersFor(config: WebConfig, platform: Platform): Provider[] {
  const offered: Provider[] = [];
  if (config.apple_client_id) offered.push("apple");
  if (config.google_client_id) offered.push("google");
  return platform === "android" ? offered.reverse() : offered;
}

/** The body of POST /api/account/forget. */
export function forgetBody(provider: Provider, idToken: string, rawNonce: string, choice: Choice) {
  return { provider, id_token: idToken, nonce: rawNonce, ...choice };
}

/** What the choice deletes, as the confirm button and summary say it. */
export function choiceSummary(choice: Choice): string {
  if (choice.delete === "account") return "your Turnip account and everything it contributed";
  return choice.period === "all"
    ? "everything you contributed, keeping your account"
    : `what you contributed in ${PERIOD_LABELS[choice.period]}`;
}

const toHex = (bytes: ArrayBuffer): string =>
  Array.from(new Uint8Array(bytes), (byte) => byte.toString(16).padStart(2, "0")).join("");

/**
 * A fresh nonce for one sign-in: the raw value goes to the farm, its
 * lowercase hex SHA-256 to Apple or Google, which put it in the ID token.
 */
export async function newNonce(): Promise<{ raw: string; hashed: string }> {
  const bytes = crypto.getRandomValues(new Uint8Array(32));
  const raw = btoa(String.fromCharCode(...bytes)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  const hashed = toHex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(raw)));
  return { raw, hashed };
}

export type Outcome =
  | { kind: "account_deleted" }
  | { kind: "contributions_deleted"; count: number }
  | { kind: "no_account" }
  | { kind: "sign_in_failed" }
  | { kind: "unavailable" }
  | { kind: "rate_limited" }
  | { kind: "failed" };

/** Reads the farm's answer to POST /api/account/forget. */
export function outcomeOf(status: number, json: unknown): Outcome {
  const body = (json ?? {}) as { sources_deleted?: unknown; error?: { details?: { reason?: unknown } } };
  if (status === 204) return { kind: "account_deleted" };
  if (status === 200 && typeof body.sources_deleted === "number") {
    return { kind: "contributions_deleted", count: body.sources_deleted };
  }
  if (status === 404 && body.error?.details?.reason === "no_account") return { kind: "no_account" };
  if (status === 401) return { kind: "sign_in_failed" };
  if (status === 503) return { kind: "unavailable" };
  if (status === 429) return { kind: "rate_limited" };
  return { kind: "failed" };
}

/** What the page tells the visitor after the request. */
export function outcomeMessage(outcome: Outcome, provider: Provider): string {
  switch (outcome.kind) {
    case "account_deleted":
      return (
        "Your Turnip account and everything it contributed are deleted. Server backups keep a copy " +
        "for up to 30 days, then it's gone. If Turnip is still on your phone, it signs out the next " +
        "time it connects."
      );
    case "contributions_deleted":
      return outcome.count === 0
        ? "There was nothing to delete: your account has no contributions from that period."
        : `Deleted your contributions from ${outcome.count} ${outcome.count === 1 ? "video" : "videos"}: ` +
            "their pose data, clips and trick names. Your account stays. Server backups keep a copy " +
            "for up to 30 days.";
    case "no_account":
      return (
        `There's no Turnip account for this ${ACCOUNT_NAMES[provider]}, so there's nothing to delete. ` +
        "Turnip on iPhone signs in with Apple, and on Android with Google. If you used another account, " +
        "sign in with that one."
      );
    case "sign_in_failed":
      return "The sign-in couldn't be verified, so nothing was deleted. Try again.";
    case "unavailable":
      return `${PROVIDER_NAMES[provider]} can't be reached right now, so nothing was deleted. Try again in a few minutes.`;
    case "rate_limited":
      return "Too many attempts from your network. Wait a minute, then try again.";
    case "failed":
      return `Something went wrong, and some data may not be deleted yet. Try again; if it keeps failing, email ${SUPPORT_EMAIL}.`;
  }
}
