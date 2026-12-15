//! Apple and Google sign-in, sessions, account deletion, notifications, and
//! the admin OIDC client.
//!
//! The Apple-auth slice (apple, sessions, account, notifications) and the
//! admin-OIDC slice (auth_client, admin) were built in parallel; this file
//! merges their module lists. `tokens` is shared by both. `google` is the
//! Android app's sign-in; it shares `jwks` with `apple`, and `sessions` and
//! `account` serve both. `forget` is deletion from the `/forget-me` page:
//! it verifies with `apple` and `google` and deletes with `account`.

pub mod account;
pub mod admin;
pub mod apple;
pub mod auth_client;
pub mod forget;
pub mod google;
pub mod jwks;
pub mod notifications;
pub mod sessions;
pub mod tokens;
