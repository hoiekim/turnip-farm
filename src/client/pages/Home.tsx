// Marketing home page, ported from turnip-ios site/index.html: same copy,
// same structure, same class names, except that the links are routes
// instead of file names (index.html, support.html, privacy.html) and the
// hero links to the app's App Store listing.
export function Home() {
  return (
    <main>
      <section className="hero">
        <div className="wrap">
          <img className="icon" src="/assets/icon-512.png" alt="" />
          <h1>Turn tricking footage into clips worth posting.</h1>
          <p className="tagline">
            Turnip scans your tricking footage, trims the dead time, crops to
            you, and drops one clip per trick straight into Photos —
            entirely on-device.
          </p>
          <div className="badge-row">
            <a
              className="btn btn-primary"
              href="https://apps.apple.com/us/app/turnip-trick-editor/id6808119173"
            >
              Download on the App Store
            </a>
            <a className="btn btn-ghost" href="https://github.com/hoiekim/turnip-ios">
              View source on GitHub
            </a>
          </div>
        </div>
      </section>

      <section className="features">
        <div className="wrap">
          <h2 className="section-title">How it works</h2>
          <p className="section-lead">
            Film a session with Turnip&apos;s own camera, or pick any video already
            in your Photos library. Turnip does the rest.
          </p>
          <div className="feature-grid">
            <div className="feature">
              <h3>Finds every trick</h3>
              <p>
                On-device pose detection scans the footage and finds every
                span of athletic motion — no manual scrubbing through dead time.
              </p>
            </div>
            <div className="feature">
              <h3>Trims the wait</h3>
              <p>
                Each clip is trimmed to the trick itself, with just enough
                buffer before and after that landings aren&apos;t cut short.
              </p>
            </div>
            <div className="feature">
              <h3>Crops to the athlete</h3>
              <p>
                Every clip is auto-cropped to follow you through the trick,
                framed for Reels, TikTok, and Shorts.
              </p>
            </div>
            <div className="feature">
              <h3>Ready to share</h3>
              <p>
                Preview, keep or discard, fine-tune the trim and crop by hand,
                then export straight to Photos with a share action on each clip.
              </p>
            </div>
          </div>
        </div>
      </section>

      <section className="privacy">
        <div className="wrap">
          <h2 className="section-title">Private by design</h2>
          <p className="section-lead">Turnip processes everything on your phone.</p>
          <div className="privacy-card">
            <ul>
              <li>Your videos never leave your phone — editing, naming, and your Profile run on-device.</li>
              <li>No account required for core editing, and no third-party analytics or ad tracking.</li>
              <li>
                Optional clip contribution (opt-in, 16+, outside the EU/EEA/UK) sends only pose keypoints and
                trick names — never video.
              </li>
              <li>Photos, camera, and microphone access are used only on your device.</li>
            </ul>
          </div>
          <p className="section-link">
            <a href="/privacy">Read the full privacy policy →</a>
          </p>
        </div>
      </section>
    </main>
  );
}
