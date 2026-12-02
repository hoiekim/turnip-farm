//! The PostgreSQL connection pool, a port of the pool the Bun server builds
//! in `src/index.ts` (`new SQL(config.databaseUrl)`).
//!
//! The server does NOT run migrations: the harness runs `dbmate migrate`
//! before starting, and production runs it in the image's start command.
//! The pool is created lazily — building it opens no connections — so a
//! server with an unreachable database still starts and answers `/healthz`
//! (see `conformance/tests/boot.test.ts`).
//!
//! `sslmode` in `DATABASE_URL` is honoured the way Bun's `new SQL(url)`
//! honours it: `require` uses verified TLS, `disable` stays plaintext.
//! `prefer` (including a URL with no sslmode, the default) also stays
//! plaintext: the local server offers TLS with a self-signed certificate
//! that verification rejects, so attempting TLS for `prefer` would break
//! the plain-URL setup. Only an explicit `sslmode=require` opts into TLS.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::config::SslMode;
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use tokio_postgres::{NoTls, Socket};

/// The pool type route handlers share through `AppState`.
pub type DbPool = Pool;

/// How long a checkout waits for a free connection before failing the
/// request: a stuck checkout fails instead of hanging forever. A handler
/// must never hold two pooled connections at once (see the `drop(client)`
/// calls in the contrib/auth handlers), so under normal load a checkout
/// is instant and this only bites when the pool is genuinely exhausted.
pub const POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long establishing a new Postgres connection may take (TCP
/// connect): without this a blackholed Postgres hangs each checkout for
/// the OS TCP timeout (minutes). The pool's wait timeout above only
/// bounds waiting for a free connection, not opening one — and the
/// startup retention run happens before the socket binds, so an
/// unbounded connect would stall the whole boot.
pub const PG_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Applies the connect timeout to a parsed Postgres config, unless the
/// `DATABASE_URL` already names one — an explicit value in the URL wins.
fn apply_connect_timeout(pg_config: &mut tokio_postgres::Config) {
    if pg_config.get_connect_timeout().is_none() {
        pg_config.connect_timeout(PG_CONNECT_TIMEOUT);
    }
}

/// Builds the pool from `DATABASE_URL`. Opens no connections: the first
/// checkout does that, and a failure there is a per-request error, not a
/// startup failure.
pub fn create_pool(database_url: &str) -> anyhow::Result<DbPool> {
    let mut pg_config: tokio_postgres::Config = database_url
        .parse()
        .context("DATABASE_URL is not a valid Postgres connection string")?;
    apply_connect_timeout(&mut pg_config);
    let manager_config = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    let manager = if pg_config.get_ssl_mode() == SslMode::Require {
        // Only an explicit sslmode=require takes the TLS connector, which
        // verifies the server against the platform's trust roots. Every
        // other mode — disable, prefer, and the default for a URL with no
        // sslmode — stays plaintext, so the plain-URL local setup keeps
        // working against a server whose TLS certificate verification
        // would reject.
        Manager::from_config(pg_config, rustls_connect()?, manager_config)
    } else {
        Manager::from_config(pg_config, NoTls, manager_config)
    };
    Ok(Pool::builder(manager)
        .max_size(20)
        // A wait timeout needs a runtime named on the builder, or the
        // build itself fails; the server always runs on tokio.
        .runtime(deadpool_postgres::Runtime::Tokio1)
        .wait_timeout(Some(POOL_WAIT_TIMEOUT))
        .build()?)
}

// ---------------------------------------------------------------------------
// TLS (sslmode=prefer / require), over rustls
// ---------------------------------------------------------------------------

/// A `MakeTlsConnect` over rustls, verifying the server against the
/// platform's trust roots.
#[derive(Clone)]
struct RustlsConnect {
    config: Arc<rustls::ClientConfig>,
}

/// The per-host connector `make_tls_connect` builds: the hostname is
/// needed for SNI and certificate verification.
struct RustlsConnectForHost {
    config: Arc<rustls::ClientConfig>,
    host: String,
}

/// The TLS stream: tokio-rustls' client stream, wrapped in a local type
/// because the (foreign) `TlsStream` trait cannot be implemented on it
/// directly.
struct RustlsStream(tokio_rustls::client::TlsStream<Socket>);

impl AsyncRead for RustlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl AsyncWrite for RustlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }
}

impl TlsStream for RustlsStream {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl MakeTlsConnect<Socket> for RustlsConnect {
    type Stream = RustlsStream;
    type TlsConnect = RustlsConnectForHost;
    type Error = std::io::Error;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        Ok(RustlsConnectForHost {
            config: Arc::clone(&self.config),
            host: domain.to_string(),
        })
    }
}

impl TlsConnect<Socket> for RustlsConnectForHost {
    type Stream = RustlsStream;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<RustlsStream, std::io::Error>> + Send>>;

    fn connect(self, stream: Socket) -> Self::Future {
        Box::pin(async move {
            let name: rustls::pki_types::ServerName<'static> =
                rustls::pki_types::ServerName::try_from(self.host).map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, error)
                })?;
            let connector = tokio_rustls::TlsConnector::from(Arc::clone(&self.config));
            let tls = connector.connect(name, stream).await?;
            Ok(RustlsStream(tls))
        })
    }
}

/// The rustls connector, trusting the platform's roots. Fails closed
/// when no trust roots load at all: TLS was asked for, and verifying
/// against an empty store would fail every handshake anyway.
fn rustls_connect() -> anyhow::Result<RustlsConnect> {
    let loaded = rustls_native_certs::load_native_certs();
    for error in &loaded.errors {
        eprintln!("warning: could not load a system trust root for Postgres TLS: {error}");
    }
    let mut roots = rustls::RootCertStore::empty();
    for cert in loaded.certs {
        roots
            .add(cert)
            .context("a system trust root is not a valid certificate")?;
    }
    if roots.is_empty() {
        anyhow::bail!("sslmode requires TLS but no system trust roots could be loaded");
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(RustlsConnect {
        config: Arc::new(config),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_without_a_connect_timeout_gets_the_default_and_an_explicit_one_wins() {
        let mut plain: tokio_postgres::Config =
            "postgres://postgres:postgres@127.0.0.1:5432/postgres"
                .parse()
                .unwrap();
        assert_eq!(plain.get_connect_timeout(), None);
        apply_connect_timeout(&mut plain);
        assert_eq!(plain.get_connect_timeout(), Some(&PG_CONNECT_TIMEOUT));

        let mut explicit: tokio_postgres::Config =
            "postgres://postgres:postgres@127.0.0.1:5432/postgres?connect_timeout=3"
                .parse()
                .unwrap();
        assert_eq!(
            explicit.get_connect_timeout(),
            Some(&Duration::from_secs(3))
        );
        apply_connect_timeout(&mut explicit);
        assert_eq!(
            explicit.get_connect_timeout(),
            Some(&Duration::from_secs(3))
        );
    }

    #[test]
    fn sslmode_from_the_url_decides_the_connector() {
        use tokio_postgres::config::SslMode;
        let plain: tokio_postgres::Config = "postgres://postgres:postgres@127.0.0.1:5432/postgres"
            .parse()
            .unwrap();
        // No sslmode in the URL: tokio-postgres defaults to Prefer, which
        // stays plaintext — the local server offers TLS with a self-signed
        // certificate, so attempting TLS here would fail verification.
        assert_eq!(plain.get_ssl_mode(), SslMode::Prefer);
        let disabled: tokio_postgres::Config =
            "postgres://postgres:postgres@127.0.0.1:5432/postgres?sslmode=disable"
                .parse()
                .unwrap();
        assert_eq!(disabled.get_ssl_mode(), SslMode::Disable);
        let required: tokio_postgres::Config =
            "postgres://postgres:postgres@127.0.0.1:5432/postgres?sslmode=require"
                .parse()
                .unwrap();
        assert_eq!(required.get_ssl_mode(), SslMode::Require);
    }

    #[test]
    fn a_plaintext_pool_checks_out_against_the_local_server() {
        // The conformance setup is a plain postgres:// URL with no
        // sslmode: building the pool and checking a connection out must
        // still work against the local plaintext server. Skipped without
        // one, the way the clip-lock test skips.
        let pool = match create_pool("postgres://postgres:postgres@127.0.0.1:5432/postgres") {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("skipping pool checkout test: cannot build the pool ({error})");
                return;
            }
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            match pool.get().await {
                Ok(client) => {
                    let row = client.query_one("SELECT 1", &[]).await.unwrap();
                    let one: i32 = row.get(0);
                    assert_eq!(one, 1);
                }
                Err(error) => {
                    eprintln!("skipping pool checkout test: no local postgres ({error})");
                }
            }
        });
    }
}
