// Privacy page for Turnip on Android, served at /privacy/android: ported
// verbatim from turnip-android site/privacy.html, the way Privacy.tsx is
// from turnip-ios: same copy, same structure, same class names. Only the
// links changed from file names to routes, and the paragraph under the
// lead pointing to the iPhone policy is the farm's own.
//
// Keep in sync with turnip-android docs/PRIVACY.md and site/privacy.html;
// do not edit the claims in this file alone.
export function PrivacyAndroid() {
  return (
    <main className="page">
      <div className="wrap">
        <h1>Privacy Policy</h1>
        <p className="lead">
          Turnip for Android. Last updated December 17, 2026. Short version:
          your videos never leave your phone. Core editing, naming, and your
          Profile run entirely on-device with no account. If you opt in to
          contributing named clips, Turnip sends pose keypoints, clip windows,
          trick names, and an account identifier derived from your Google
          account to improve Turnip&apos;s trick detection. Turnip never sells
          your data, shows ads, or tracks you across apps or websites.
        </p>
        <p>
          Using Turnip on iPhone? See the{" "}
          <a href="/privacy">iPhone privacy policy</a>.
        </p>

        <div className="faq">
          <div className="faq-item">
            <h3>What never leaves your phone</h3>
            <p>
              Turnip never uploads your videos, video frames, thumbnails, audio,
              location, contacts, or gallery identifiers. Your Profile —
              achievements, saved-clip history, whether a clip shows you, and
              anything learned by on-device personalization — stays on your
              phone. Clips marked as someone else are never contributed.
            </p>
          </div>

          <div className="faq-item">
            <h3>What Turnip collects when you opt in to Contribute named clips</h3>
            <p>
              Contributing is optional and off by default, and everything else
              in Turnip works without an account. Nothing below is sent unless
              you turn on <strong>Contribute named clips</strong> in Settings,
              sign in with Google, and agree on the confirmation sheet. Then
              Turnip sends the following over HTTPS to Turnip&apos;s server (
              <code>turnip.hoie.kim</code>) to improve Turnip&apos;s on-device
              trick-detection model and shared trick vocabulary:
            </p>
            <p>
              <strong>Account identifier:</strong> when you sign in with Google,
              Google gives Turnip a sign-in token. Besides your Google
              account&apos;s ID, the token carries your name, email address, and
              profile picture; Turnip&apos;s server discards those unread. It
              keeps only an identifier computed from your Google account&apos;s
              ID with a one-way keyed hash, used for sign-in, rate limiting,
              abuse prevention, and account deletion. Turnip stores no name,
              email address, or picture.
            </p>
            <p>
              <strong>Pose keypoints:</strong> whole-session 2D body-joint
              coordinates (stick-figure keypoints, never pixels or faces) for
              videos containing clips you named and marked as yourself, keyed by
              a one-way SHA-256 hash of the video&apos;s identifier. Pose
              keypoints are <strong>not anonymous</strong>: movement patterns
              can be identifying, and a sequence can be matched to a video of
              the same clip.
            </p>
            <p>
              <strong>Clip windows, trick names, and label provenance:</strong>{" "}
              each contributed clip&apos;s start and end frames, its trick names
              from Turnip&apos;s shared vocabulary, and how each name was given
              (typed, picked from the vocabulary, or suggested by the model). A
              typed name not yet in the vocabulary — or two names you mark as
              the same trick — is sent on its own as a vocabulary suggestion,
              with no clip, pose, or source attached.
            </p>
            <p>
              <strong>Country or region (checked, not stored):</strong> the
              country of your SIM card, mobile network, or region setting, sent
              when recording your agreement and registering a source solely to
              enforce regional availability; checked in memory and never stored.
            </p>
            <p>
              Contributed data is used only for app functionality, abuse
              prevention, and training Turnip&apos;s trick-detection models.
            </p>
          </div>

          <div className="faq-item">
            <h3>Consent and 16+ age requirement</h3>
            <p>
              You must be <strong>16 or older</strong> to contribute clips.
              Before anything is uploaded, Turnip presents a one-time
              confirmation sheet per account where you confirm you are 16 or
              older and tap <strong>Agree and Contribute</strong>. The server
              records your agreement with the disclosure version shown; if the
              terms change, Turnip asks again before sending more clips. After
              you agree, named clips marked as you are uploaded in the
              background when you save. You can turn off{" "}
              <strong>Contribute named clips</strong> in Settings at any time to
              stop future uploads and clear anything waiting to send.
            </p>
          </div>

          <div className="faq-item">
            <h3>Retention and deleting your data</h3>
            <p>
              Contributions remain linked to your account until you delete it,
              or until your account has been inactive for{" "}
              <strong>24 months</strong>, after which the account and its
              contributions are deleted.
            </p>
            <p>
              You can delete your account at any time in the app under{" "}
              <strong>Settings &rarr; Contribution &rarr; Delete My Account</strong>
              . Deleting your account deletes your account record and all
              contributions linked to it — including contributions from earlier
              installs.
            </p>
            <p>
              Without the app, go to{" "}
              <a href="/forget-me">turnip.hoie.kim/forget-me</a> and sign in
              with the same Google account. There you can delete your account
              and everything it contributed, or only your contributions from the
              last day, week, or month, or from all time, keeping your account.
            </p>
            <p>
              <strong>What remains after deletion:</strong> trick-detection
              models already trained on contributed data stay as they are, and
              routine server backups may retain deleted data for up to{" "}
              <strong>30 days</strong> before expiring.
            </p>
          </div>

          <div className="faq-item">
            <h3>Regional availability (EU, EEA, and UK exclusion)</h3>
            <p>
              Contributing clips is not offered in the European Union, the
              European Economic Area, or the United Kingdom, or when no country
              or region can be read from your phone. Both the app and the server
              enforce this restriction.
            </p>
          </div>

          <div className="faq-item">
            <h3>Vocabulary and model update checks</h3>
            <p>
              Whether or not you contribute, the app checks{" "}
              <code>turnip.hoie.kim</code> over HTTPS for updates to the shared
              trick vocabulary (at most every six hours) and for new on-device
              trick-detection models (on launch and when you return to the
              app). Those requests carry no account, no user identifier, and
              none of your videos or data. Standard server access logs are kept
              for at most 30 days.
            </p>
          </div>

          <div className="faq-item">
            <h3>Device permissions and on-device storage</h3>
            <p>
              <strong>Videos access:</strong> used on your phone to show your
              videos, save exported clips, and delete a saved clip&apos;s video
              from your gallery if you explicitly ask Turnip to; Android asks
              you to confirm each deletion. On Android 14 and later you can
              allow access to selected videos only.
            </p>
            <p>
              <strong>Camera and microphone access:</strong> requested only if
              you record inside the app. Recordings save straight to your
              gallery and never leave your phone. The in-app camera also reads
              the phone&apos;s motion sensors to level recordings; those readings
              stay inside your video file or are discarded immediately.
            </p>
            <p>
              <strong>On-device library and caches:</strong> your Profile clip
              library, stored poses, and pose analysis caches live in the
              app&apos;s private storage, as do contributions waiting to upload
              and, while you&apos;re signed in, your session with Turnip&apos;s
              server. They are left out of Android backups and device
              transfers, so uninstalling Turnip deletes them. Turning off{" "}
              <strong>Learn from my clips</strong> in Settings deletes the
              personalization cache.
            </p>
          </div>

          <div className="faq-item">
            <h3>Third parties and service providers</h3>
            <p>
              Turnip includes no third-party analytics or advertising SDKs. Pose
              detection runs on your phone with Google&apos;s LiteRT (TensorFlow
              Lite), which transmits no data. Opted-in contribution data, model
              updates, and the trick vocabulary are hosted using{" "}
              <strong>DigitalOcean</strong> (application server and database)
              and <strong>Cloudflare R2</strong> (pose data and model file
              storage), and sign-in uses <strong>Google</strong> (Sign in with
              Google, through Google Play services on your phone).
            </p>
          </div>

          <div className="faq-item">
            <h3>Children&apos;s privacy</h3>
            <p>
              Core on-device editing collects no personal data. Contributing
              clips requires confirming you are 16 or older, and Turnip does not
              knowingly collect personal data from children under 16. If you
              believe someone under 16 has contributed data, email{" "}
              <a href="mailto:turnip@hoie.kim">turnip@hoie.kim</a> and we will
              remove it.
            </p>
          </div>

          <div className="faq-item">
            <h3>Questions</h3>
            <p>
              Reach out any time — see the <a href="/support">support page</a> or
              email <a href="mailto:turnip@hoie.kim">turnip@hoie.kim</a>. The
              full technical breakdown behind this policy is kept up to date in
              the{" "}
              <a href="https://github.com/hoiekim/turnip-android/blob/main/docs/PRIVACY.md">
                source repo
              </a>
              .
            </p>
          </div>
        </div>
      </div>
    </main>
  );
}
