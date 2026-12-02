//! Apple sign-in, sessions, account deletion, notifications, and the admin
//! OIDC client — a port of `src/auth/`.
//!
//! The Apple-auth slice (apple, sessions, account, notifications) and the
//! admin-OIDC slice (auth_client, admin) were built in parallel; this file
//! merges their module lists. `tokens` is shared by both.

pub mod account;
pub mod admin;
pub mod apple;
pub mod auth_client;
pub mod notifications;
pub mod sessions;
pub mod tokens;
