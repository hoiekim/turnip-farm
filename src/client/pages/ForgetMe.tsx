import { useEffect, useMemo, useRef, useState } from "react";
import {
  APP_STORE_URL,
  type Choice,
  choiceSummary,
  forgetBody,
  newNonce,
  type Outcome,
  outcomeMessage,
  outcomeOf,
  type Period,
  PERIOD_LABELS,
  PLAY_STORE_URL,
  platformOf,
  type Provider,
  PROVIDER_NAMES,
  providersFor,
  SUPPORT_EMAIL,
  type WebConfig,
} from "../forget";

// The account deletion page Google Play links to from the store listing
// (BACKEND_DESIGN.md §1.2.32): the in-app steps first, then deletion
// without the app by signing in with Apple or Google, then what is deleted
// and what is kept. It never sends the visitor to the app on its own, and
// it loads Apple's and Google's scripts only once the visitor asks to sign
// in.

const APPLE_SCRIPT = "https://appleid.cdn-apple.com/appleauth/static/jsapi/appleid/1/en_US/appleid.auth.js";
const GOOGLE_SCRIPT = "https://accounts.google.com/gsi/client";

interface AppleAuthorization {
  authorization: { id_token: string; state?: string };
}

declare global {
  interface Window {
    AppleID?: {
      auth: {
        init(config: {
          clientId: string;
          redirectURI: string;
          state: string;
          nonce: string;
          usePopup: boolean;
        }): void;
        renderButton?(): void;
      };
    };
    google?: {
      accounts: {
        id: {
          initialize(config: {
            client_id: string;
            nonce: string;
            callback(response: { credential: string }): void;
            auto_select: boolean;
          }): void;
          renderButton(parent: HTMLElement, options: Record<string, string | number>): void;
        };
      };
    };
  }
}

const scripts = new Map<string, Promise<void>>();

/** Loads a script once; a failed load can be retried. */
function loadScript(src: string): Promise<void> {
  let loading = scripts.get(src);
  if (!loading) {
    loading = new Promise<void>((resolve, reject) => {
      const script = document.createElement("script");
      script.src = src;
      script.async = true;
      script.onload = () => resolve();
      script.onerror = () => {
        scripts.delete(src);
        script.remove();
        reject(new Error(`Couldn't load ${src}`));
      };
      document.head.appendChild(script);
    });
    scripts.set(src, loading);
  }
  return loading;
}

type Nonce = { raw: string; hashed: string };
type ScriptState = "loading" | "ready" | "failed";

type Step =
  | { kind: "choose" }
  | { kind: "sign_in"; nonce: Nonce; state: string }
  | { kind: "confirm"; provider: Provider; idToken: string; rawNonce: string }
  | { kind: "working"; provider: Provider }
  | { kind: "done"; provider: Provider; outcome: Outcome };

const PLATFORM_APP: Record<Provider, string> = {
  apple: "Turnip on iPhone signs in with Apple",
  google: "Turnip on Android signs in with Google",
};

function StoreLinks({ androidFirst }: { androidFirst: boolean }) {
  const appStore = (
    <a key="ios" className="btn btn-ghost" href={APP_STORE_URL}>
      Turnip on the App Store
    </a>
  );
  const play = (
    <a key="android" className="btn btn-ghost" href={PLAY_STORE_URL}>
      Turnip on Google Play
    </a>
  );
  return <div className="forget-actions">{androidFirst ? [play, appStore] : [appStore, play]}</div>;
}

function DeleteWithoutApp({ config, platform }: { config: WebConfig; platform: ReturnType<typeof platformOf> }) {
  const providers = providersFor(config, platform);
  const [choice, setChoice] = useState<Choice>({ delete: "account" });
  const [period, setPeriod] = useState<Period>("week");
  const [step, setStep] = useState<Step>({ kind: "choose" });
  const [loaded, setLoaded] = useState<Partial<Record<Provider, ScriptState>>>({});
  const [signInError, setSignInError] = useState<string | null>(null);
  const googleButton = useRef<HTMLDivElement>(null);

  async function startSignIn() {
    setSignInError(null);
    const nonce = await newNonce();
    const state = (await newNonce()).raw;
    setStep({ kind: "sign_in", nonce, state });
    for (const provider of providers) {
      if (loaded[provider] === "ready") continue;
      setLoaded((current) => ({ ...current, [provider]: "loading" }));
      loadScript(provider === "apple" ? APPLE_SCRIPT : GOOGLE_SCRIPT).then(
        () => setLoaded((current) => ({ ...current, [provider]: "ready" })),
        () => setLoaded((current) => ({ ...current, [provider]: "failed" })),
      );
    }
  }

  // Apple: its script draws the button into #appleid-signin on init, opens
  // a popup on click, and reports back with document events.
  useEffect(() => {
    if (step.kind !== "sign_in" || loaded.apple !== "ready" || !config.apple_client_id) return;
    const appleId = window.AppleID;
    if (!appleId) return;
    appleId.auth.init({
      clientId: config.apple_client_id,
      redirectURI: `${window.location.origin}/forget-me`,
      state: step.state,
      nonce: step.nonce.hashed,
      usePopup: true,
    });
    if (!document.getElementById("appleid-signin")?.hasChildNodes()) appleId.auth.renderButton?.();
    const onSuccess = (event: Event) => {
      const { authorization } = (event as CustomEvent<AppleAuthorization>).detail;
      if (authorization.state !== step.state) {
        setSignInError("Sign in with Apple answered for a different request. Try again.");
        return;
      }
      setStep({ kind: "confirm", provider: "apple", idToken: authorization.id_token, rawNonce: step.nonce.raw });
    };
    const onFailure = (event: Event) => {
      const error = (event as CustomEvent<{ error?: string }>).detail?.error;
      if (error === "popup_closed_by_user" || error === "user_cancelled_authorize") return;
      setSignInError("Sign in with Apple didn't finish. Try again.");
    };
    document.addEventListener("AppleIDSignInOnSuccess", onSuccess);
    document.addEventListener("AppleIDSignInOnFailure", onFailure);
    return () => {
      document.removeEventListener("AppleIDSignInOnSuccess", onSuccess);
      document.removeEventListener("AppleIDSignInOnFailure", onFailure);
    };
  }, [step, loaded.apple, config.apple_client_id]);

  // Google: Identity Services draws its button and calls back with the ID token.
  useEffect(() => {
    if (step.kind !== "sign_in" || loaded.google !== "ready" || !config.google_client_id) return;
    const gis = window.google?.accounts.id;
    const parent = googleButton.current;
    if (!gis || !parent) return;
    gis.initialize({
      client_id: config.google_client_id,
      nonce: step.nonce.hashed,
      auto_select: false,
      callback: ({ credential }) =>
        setStep({ kind: "confirm", provider: "google", idToken: credential, rawNonce: step.nonce.raw }),
    });
    parent.replaceChildren();
    gis.renderButton(parent, { type: "standard", theme: "outline", size: "large", text: "signin_with", width: 240 });
  }, [step, loaded.google, config.google_client_id]);

  async function forget(provider: Provider, idToken: string, rawNonce: string) {
    setStep({ kind: "working", provider });
    let outcome: Outcome;
    try {
      const res = await fetch("/api/account/forget", {
        method: "POST",
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify(forgetBody(provider, idToken, rawNonce, choice)),
      });
      const json: unknown = res.status === 204 ? null : await res.json().catch(() => null);
      outcome = outcomeOf(res.status, json);
    } catch {
      outcome = { kind: "failed" };
    }
    setStep({ kind: "done", provider, outcome });
  }

  const choosing = step.kind === "choose";
  const succeeded =
    step.kind === "done" && (step.outcome.kind === "account_deleted" || step.outcome.kind === "contributions_deleted");

  return (
    <>
      <fieldset className="forget-choice" disabled={!choosing}>
        <legend>1. Choose what to delete</legend>
        <label>
          <input
            type="radio"
            name="delete"
            checked={choice.delete === "account"}
            onChange={() => setChoice({ delete: "account" })}
          />
          <span>
            <strong>My account</strong> and everything it contributed.
          </span>
        </label>
        {/* The period picker sits outside the radio's <label>, which may hold only one control. */}
        <div className="forget-option">
          <input
            type="radio"
            name="delete"
            id="forget-contributions"
            aria-describedby="forget-contributions-note"
            checked={choice.delete === "contributions"}
            onChange={() => setChoice({ delete: "contributions", period })}
          />
          <span>
            <label htmlFor="forget-contributions">
              <strong>Only my contributions</strong> from
            </label>{" "}
            <select
              aria-label="Period"
              value={period}
              onChange={(event) => {
                const picked = event.target.value as Period;
                setPeriod(picked);
                setChoice({ delete: "contributions", period: picked });
              }}
            >
              {(Object.keys(PERIOD_LABELS) as Period[]).map((key) => (
                <option key={key} value={key}>
                  {PERIOD_LABELS[key]}
                </option>
              ))}
            </select>
            .{" "}
            <span id="forget-contributions-note">
              Your account stays, and so does Contribute named clips; turn it off in the app to stop sending more.
            </span>
          </span>
        </div>
      </fieldset>

      <div className="forget-step">
        <h3>2. Sign in with the account you use in Turnip</h3>
        <p className="dim">
          {providers.map((provider) => PLATFORM_APP[provider]).join("; ")}. Signing in only proves the account is
          yours; it doesn&apos;t create one.
        </p>

        {step.kind === "choose" && (
          <div className="forget-actions">
            <button type="button" className="btn btn-primary" onClick={() => void startSignIn()}>
              Continue to sign in
            </button>
          </div>
        )}

        {step.kind === "sign_in" && (
          <>
            <div className="forget-providers">
              {providers.map((provider) =>
                loaded[provider] === "failed" ? (
                  <p key={provider} className="forget-error">
                    Couldn&apos;t load Sign in with {PROVIDER_NAMES[provider]}. Check your connection and try again.
                  </p>
                ) : provider === "apple" ? (
                  <div
                    key="apple"
                    id="appleid-signin"
                    className="forget-provider"
                    data-color="white"
                    data-border="false"
                    data-type="sign-in"
                    aria-busy={loaded.apple !== "ready"}
                  />
                ) : (
                  <div key="google" ref={googleButton} className="forget-provider" aria-busy={loaded.google !== "ready"} />
                ),
              )}
            </div>
            {signInError && <p className="forget-error">{signInError}</p>}
            <div className="forget-actions">
              <button type="button" className="btn btn-ghost" onClick={() => setStep({ kind: "choose" })}>
                Back
              </button>
            </div>
          </>
        )}

        {step.kind === "confirm" && (
          <div className="forget-notice" role="alert">
            <p>
              Signed in with {PROVIDER_NAMES[step.provider]}. Delete {choiceSummary(choice)}? This can&apos;t be
              undone.
            </p>
            <div className="forget-actions">
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => void forget(step.provider, step.idToken, step.rawNonce)}
              >
                Delete
              </button>
              <button type="button" className="btn btn-ghost" onClick={() => setStep({ kind: "choose" })}>
                Cancel
              </button>
            </div>
          </div>
        )}

        {step.kind === "working" && (
          <p className="forget-notice" role="status">
            Deleting…
          </p>
        )}

        {step.kind === "done" && (
          <div className={succeeded ? "forget-notice is-done" : "forget-notice"} role="status">
            <p>{outcomeMessage(step.outcome, step.provider)}</p>
            {step.outcome.kind !== "account_deleted" && (
              <div className="forget-actions">
                <button type="button" className="btn btn-ghost" onClick={() => setStep({ kind: "choose" })}>
                  {succeeded ? "Delete something else" : "Try again"}
                </button>
              </div>
            )}
          </div>
        )}
      </div>
    </>
  );
}

function useWebConfig(): WebConfig | "loading" | "failed" {
  const [config, setConfig] = useState<WebConfig | "loading" | "failed">("loading");
  useEffect(() => {
    fetch("/api/auth/web", { headers: { Accept: "application/json" } })
      .then((res) => (res.ok ? (res.json() as Promise<WebConfig>) : Promise.reject(new Error(String(res.status)))))
      .then(setConfig, () => setConfig("failed"));
  }, []);
  return config;
}

export function ForgetMe() {
  const platform = useMemo(() => platformOf(navigator.userAgent, navigator.maxTouchPoints), []);
  const config = useWebConfig();
  const offered = typeof config === "object" ? providersFor(config, platform) : [];

  return (
    <main className="page forget">
      <div className="wrap">
        <h1>Delete your Turnip account or data</h1>
        <p className="lead">
          Turnip keeps an account only if you turn on <strong>Contribute named clips</strong> and sign in. You can
          delete that account, and everything it contributed, in the app or on this page. You can also delete just
          what you contributed recently and keep the account. Your videos never leave your phone, so there are none
          to delete here.
        </p>

        <section>
          <h2>Delete in the app</h2>
          <ol className="forget-steps">
            <li>
              Open <strong>Turnip</strong> and tap the gear to open <strong>Settings</strong>.
            </li>
            <li>
              Under <strong>Contribution</strong>, tap <strong>Delete My Account</strong>. It&apos;s there while
              you&apos;re signed in.
            </li>
            <li>Confirm. The account and everything it contributed are deleted right away.</li>
          </ol>
          <p className="dim">
            To stop contributing without deleting anything, turn off <strong>Contribute named clips</strong> in the
            same place. Don&apos;t have Turnip on this phone anymore? Use the steps below, or reinstall it:
          </p>
          <StoreLinks androidFirst={platform === "android"} />
        </section>

        <section>
          <h2>Delete without the app</h2>
          {config === "loading" ? (
            <p className="dim">Loading…</p>
          ) : config === "failed" ? (
            <p className="forget-error">
              Turnip&apos;s server can&apos;t be reached right now. Try again later, or delete in the app.
            </p>
          ) : offered.length === 0 ? (
            <p className="dim">
              Deleting from the web isn&apos;t available right now. Delete in the app, or email{" "}
              <a href={`mailto:${SUPPORT_EMAIL}`}>{SUPPORT_EMAIL}</a>.
            </p>
          ) : (
            <DeleteWithoutApp config={config} platform={platform} />
          )}
        </section>

        <section>
          <h2>What gets deleted</h2>
          <div className="forget-table">
            <table>
              <thead>
                <tr>
                  <th scope="col">Data</th>
                  <th scope="col">Delete my account</th>
                  <th scope="col">Delete only my contributions</th>
                </tr>
              </thead>
              <tbody>
                <tr>
                  <th scope="row">Your account: its Apple or Google identifier and sign-in sessions</th>
                  <td>Deleted</td>
                  <td>Kept</td>
                </tr>
                <tr>
                  <th scope="row">Turnip&apos;s access to your Apple ID (Sign in with Apple)</th>
                  <td>Revoked</td>
                  <td>Kept</td>
                </tr>
                <tr>
                  <th scope="row">Pose keypoints, clip windows and trick names from your videos</th>
                  <td>Deleted, for every video</td>
                  <td>Deleted, for each video you contributed in the period</td>
                </tr>
                <tr>
                  <th scope="row">Trick names and synonyms you suggested for the vocabulary</th>
                  <td>Deleted</td>
                  <td>Deleted, if suggested in the period</td>
                </tr>
                <tr>
                  <th scope="row">Your consent record (16 or older, the disclosure you agreed to)</th>
                  <td>Deleted</td>
                  <td>Kept</td>
                </tr>
                <tr>
                  <th scope="row">Reports you filed about a clip or name</th>
                  <td>Deleted</td>
                  <td>Kept until they expire, 30 days after filing</td>
                </tr>
              </tbody>
            </table>
          </div>
        </section>

        <section>
          <h2>What&apos;s kept, and for how long</h2>
          <ul>
            <li>
              <strong>Backups:</strong> routine server backups keep deleted data for up to 30 days, then expire.
            </li>
            <li>
              <strong>Server access logs:</strong> kept for up to 30 days.
            </li>
            <li>
              <strong>Trained models:</strong> trick-detection models already trained on your contributions stay as
              they are. Deleted data is left out of every later training run.
            </li>
            <li>
              <strong>Data another account took over:</strong> if a different Turnip account contributed to the same
              video more recently, that video&apos;s data belongs to that account and isn&apos;t deleted here. Delete
              My Account in the app also deletes the videos that app contributed.
            </li>
            <li>
              <strong>Inactive accounts:</strong> an account unused for 24 months is deleted with everything it
              contributed.
            </li>
            <li>
              <strong>Videos and your Profile:</strong> they stay on your phone and are never sent to Turnip&apos;s
              server, so there&apos;s nothing of them to delete here.
            </li>
          </ul>
          <p className="dim">
            Everything Turnip collects is in the privacy policy for <a href="/privacy">iPhone</a> and for{" "}
            <a href="/privacy/android">Android</a>. Questions? Email{" "}
            <a href={`mailto:${SUPPORT_EMAIL}`}>{SUPPORT_EMAIL}</a>.
          </p>
        </section>
      </div>
    </main>
  );
}
