//! Declarative `hoie-database` schema and idempotent migration runner
//! (BACKEND_DESIGN.md §2–§3).
//!
//! All 16 live tables, their constraints and indexes, and the v1
//! `label_taxonomy` seed live here as the single source of truth. Both the
//! production container entrypoint (`turnip-farm-server migrate --wait`) and
//! the conformance/test harness invoke this module.

use std::time::Duration;

use anyhow::Context as _;
use hoie_database_client::{
    Client, ColumnDef, Db, DbError, Expr, Func, IndexDef, Insert, OnDelete, TableDef, Type, Value,
    call, col, list,
};

use crate::db::parse_config;

/// The v1 label taxonomy seed rows (`raw`, `canonical`, `taxonomy_version`).
pub const SEED_TAXONOMY_V1: [(&str, &str, i64); 6] = [
    ("cork", "cork", 1),
    ("corkscrew", "cork", 1),
    ("gainer", "gainer", 1),
    ("cartfull", "cartfull", 1),
    ("hook", "hook", 1),
    ("scoot", "scoot", 1),
];

/// Default pose engine recorded for sources whose client omits `pose_engine`
/// (pre-RTMPose clients and existing rows).
pub const DEFAULT_POSE_ENGINE: &str = "movenet-mp-lightning-384";

/// Allow-list of pose engine identifiers accepted on `POST /api/sources` and
/// enforced by `sources_pose_engine_check`.
pub const ALLOWED_POSE_ENGINES: &[&str] = &[
    "movenet-mp-lightning-384",
    "rtmpose-t-256x192",
    "rtmpose-s-256x192",
];

/// Exact 64-character lowercase hexadecimal check (`^[0-9a-f]{64}$`):
/// length 64 and stripping all 16 lowercase hex digits leaves the empty string.
fn is_hex64(column: &str) -> Expr {
    let mut stripped = col(column);
    for ch in [
        "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "a", "b", "c", "d", "e", "f",
    ] {
        stripped = call(Func::Replace, [stripped, ch.into(), "".into()]);
    }
    col(column).length().eq(64).and(stripped.eq(""))
}

/// Non-empty and free of leading/trailing ASCII spaces (`x <> '' AND x = btrim(x)`).
fn is_trimmed_nonempty(column: &str) -> Expr {
    col(column).ne("").and(col(column).eq(col(column).trim()))
}

fn text_list(items: &[&str]) -> Expr {
    list(items.iter().map(|s| Expr::from(*s)))
}

/// All 16 live application tables in topological foreign-key creation order.
pub fn tables() -> Vec<TableDef> {
    let users = TableDef::new("users")
        .column(ColumnDef::new("id", Type::Text))
        .column(ColumnDef::new("reputation", Type::Float).default(1.0_f64))
        .column(ColumnDef::new("is_blocked", Type::Bool).default(false))
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("updated_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("apple_refresh_token", Type::Bytes).nullable())
        .column(ColumnDef::new("last_active_at", Type::Timestamp).default_now())
        .primary_key(["id"])
        .index(IndexDef::new("users_last_active_at_idx").on(["last_active_at"]));

    let sessions = TableDef::new("sessions")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("user_id", Type::Text))
        .column(ColumnDef::new("token_hash", Type::Text))
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("last_used_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("expires_at", Type::Timestamp))
        .primary_key(["id"])
        .unique("sessions_token_hash_key", ["token_hash"])
        .index(IndexDef::new("sessions_user_id_idx").on(["user_id"]))
        .index(IndexDef::new("sessions_expires_at_idx").on(["expires_at"]))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .check("sessions_token_hash_hex", is_hex64("token_hash"));

    let consents = TableDef::new("consents")
        .column(ColumnDef::new("user_id", Type::Text))
        .column(ColumnDef::new("disclosure_version", Type::Int))
        .column(ColumnDef::new("agreed_at", Type::Timestamp).default_now())
        .primary_key(["user_id", "disclosure_version"])
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .check(
            "consents_disclosure_version_check",
            col("disclosure_version").gt(0),
        );

    let sources = TableDef::new("sources")
        .column(ColumnDef::new("id", Type::Text))
        .column(ColumnDef::new("frame_count", Type::Int))
        .column(ColumnDef::new("sample_rate", Type::Float))
        .column(ColumnDef::new("keypoint_format", Type::Text).default("tkp1"))
        .column(ColumnDef::new("pose_engine", Type::Text).default(DEFAULT_POSE_ENGINE))
        .column(ColumnDef::new("r2_key", Type::Text))
        .column(ColumnDef::new("sha256", Type::Text).nullable())
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("updated_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("source_key_hash", Type::Text))
        .column(ColumnDef::new("holdout", Type::Bool).default(false))
        .column(ColumnDef::new("ingested_at", Type::Timestamp).nullable())
        .primary_key(["id"])
        .index(
            IndexDef::new("sources_created_id_idx")
                .on_desc("created_at")
                .on_desc("id"),
        )
        .check("sources_id_hex", is_hex64("id"))
        .check("sources_frame_count_check", col("frame_count").gt(0))
        .check(
            "sources_sha_hex",
            col("sha256").is_null().or(is_hex64("sha256")),
        )
        .check("sources_source_key_hash_hex", is_hex64("source_key_hash"))
        .check(
            "sources_pose_engine_check",
            col("pose_engine").in_list(text_list(ALLOWED_POSE_ENGINES)),
        );

    let source_attribution = TableDef::new("source_attribution")
        .column(ColumnDef::new("source_id", Type::Text))
        .column(ColumnDef::new("user_id", Type::Text))
        .column(ColumnDef::new("attributed_at", Type::Timestamp).default_now())
        .primary_key(["source_id"])
        .index(IndexDef::new("source_attribution_user_id_idx").on(["user_id"]))
        .index(IndexDef::new("source_attribution_attributed_at_idx").on(["attributed_at"]))
        .foreign_key(["source_id"], "sources", OnDelete::Cascade)
        .foreign_key(["user_id"], "users", OnDelete::Cascade);

    let clips = TableDef::new("clips")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("source_id", Type::Text))
        .column(ColumnDef::new("start_frame", Type::Int))
        .column(ColumnDef::new("end_frame", Type::Int))
        .column(ColumnDef::new("auto_detected", Type::Bool).default(false))
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("updated_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("proposal_model_version", Type::Text).nullable())
        .column(
            ColumnDef::new("suggested_names", Type::list(Type::Text))
                .default(Value::List(Vec::new())),
        )
        .column(ColumnDef::new("suggestions_withheld", Type::Bool).default(false))
        .primary_key(["id"])
        .index(IndexDef::new("clips_source_id_idx").on(["source_id"]))
        .foreign_key(["source_id"], "sources", OnDelete::Cascade)
        .check("clips_start_frame_check", col("start_frame").ge(0))
        .check("clips_frame_order", col("end_frame").gt(col("start_frame")))
        .check(
            "clips_suggestions_need_model",
            col("proposal_model_version").is_not_null().or(
                call(Func::ListLen, [col("suggested_names")])
                    .eq(0)
                    .and(col("suggestions_withheld").eq(false)),
            ),
        );

    let labels = TableDef::new("labels")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("clip_id", Type::Uuid))
        .column(ColumnDef::new("trick_name", Type::Text))
        .column(ColumnDef::new("taxonomy_version", Type::Int))
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("updated_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("origin", Type::Text).default("typed"))
        .primary_key(["id"])
        .index(
            IndexDef::new("labels_clip_trick_uniq")
                .on(["clip_id"])
                .on_expr(col("trick_name").lower())
                .unique(),
        )
        .foreign_key(["clip_id"], "clips", OnDelete::Cascade)
        .check("labels_trick_name_check", is_trimmed_nonempty("trick_name"))
        .check(
            "labels_origin_check",
            col("origin").in_list(text_list(&["typed", "vocabulary", "model"])),
        );

    let label_taxonomy = TableDef::new("label_taxonomy")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("raw", Type::Text))
        .column(ColumnDef::new("canonical", Type::Text))
        .column(ColumnDef::new("taxonomy_version", Type::Int))
        .column(ColumnDef::new("first_seen", Type::Timestamp).default_now())
        .primary_key(["id"])
        .unique("label_taxonomy_raw_version_uniq", ["raw", "taxonomy_version"])
        .index(
            IndexDef::new("label_taxonomy_lookup_idx")
                .on(["raw"])
                .on_desc("taxonomy_version"),
        );

    let label_candidates = TableDef::new("label_candidates")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("name", Type::Text))
        .column(ColumnDef::new("account_hash", Type::Text))
        .column(ColumnDef::new("submitted_at", Type::Timestamp).default_now())
        .primary_key(["id"])
        .index(
            IndexDef::new("label_candidates_name_account_uniq")
                .on_expr(col("name").lower())
                .on(["account_hash"])
                .unique(),
        )
        .index(IndexDef::new("label_candidates_account_hash_idx").on(["account_hash"]))
        .index(IndexDef::new("label_candidates_submitted_at_idx").on(["submitted_at"]))
        .check(
            "label_candidates_name_check",
            is_trimmed_nonempty("name").and(col("name").length().le(64)),
        )
        .check("label_candidates_account_hash_hex", is_hex64("account_hash"));

    let synonym_candidates = TableDef::new("synonym_candidates")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("name", Type::Text))
        .column(ColumnDef::new("same_as", Type::Text))
        .column(ColumnDef::new("account_hash", Type::Text))
        .column(ColumnDef::new("submitted_at", Type::Timestamp).default_now())
        .primary_key(["id"])
        .index(
            IndexDef::new("synonym_candidates_pair_account_uniq")
                .on_expr(col("name").lower())
                .on_expr(col("same_as").lower())
                .on(["account_hash"])
                .unique(),
        )
        .index(IndexDef::new("synonym_candidates_account_hash_idx").on(["account_hash"]))
        .index(IndexDef::new("synonym_candidates_submitted_at_idx").on(["submitted_at"]))
        .check(
            "synonym_candidates_name_check",
            is_trimmed_nonempty("name").and(col("name").length().le(64)),
        )
        .check(
            "synonym_candidates_same_as_check",
            is_trimmed_nonempty("same_as").and(col("same_as").length().le(64)),
        )
        .check(
            "synonym_candidates_account_hash_hex",
            is_hex64("account_hash"),
        );

    let models = TableDef::new("models")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("version", Type::Text))
        .column(ColumnDef::new("model_type", Type::Text).default("trick-detection"))
        .column(ColumnDef::new("taxonomy_version", Type::Int))
        .column(ColumnDef::new("r2_key", Type::Text))
        .column(ColumnDef::new("sha256", Type::Text))
        .column(ColumnDef::new("byte_size", Type::Int).nullable())
        .column(ColumnDef::new("min_client_version", Type::Text).nullable())
        .column(ColumnDef::new("input_desc", Type::Json).nullable())
        .column(ColumnDef::new("output_desc", Type::Json).nullable())
        .column(ColumnDef::new("holdout_report_r2_key", Type::Text).nullable())
        .column(ColumnDef::new("training_run_id", Type::Text).nullable())
        .column(
            ColumnDef::new("val_metrics", Type::Json)
                .default(Value::Json(serde_json::json!({}).into())),
        )
        .column(ColumnDef::new("promoted_at", Type::Timestamp).nullable())
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .column(
            ColumnDef::new("name_metrics", Type::Json)
                .default(Value::Json(serde_json::json!({}).into())),
        )
        .primary_key(["id"])
        .unique("models_version_key", ["version"])
        .index(
            IndexDef::new("models_promoted_at_idx")
                .on_desc("promoted_at")
                .filter(col("promoted_at").is_not_null()),
        )
        .check("models_model_type_check", col("model_type").eq("trick-detection"))
        .check("models_sha256_hex", is_hex64("sha256"));

    let model_training_sources = TableDef::new("model_training_sources")
        .column(ColumnDef::new("model_version", Type::Text))
        .column(ColumnDef::new("source_id", Type::Text))
        .primary_key(["source_id", "model_version"])
        .index(IndexDef::new("model_training_sources_model_version_idx").on(["model_version"]))
        .foreign_key_to(["model_version"], "models", ["version"], OnDelete::Restrict)
        .foreign_key(["source_id"], "sources", OnDelete::Cascade);

    let model_training_source_pages = TableDef::new("model_training_source_pages")
        .column(ColumnDef::new("model_version", Type::Text))
        .column(ColumnDef::new("model_sha256", Type::Text))
        .column(ColumnDef::new("source_id", Type::Text))
        .column(ColumnDef::new("staged_at", Type::Timestamp).default_now())
        .primary_key(["model_version", "model_sha256", "source_id"])
        .index(IndexDef::new("model_training_source_pages_staged_at_idx").on(["staged_at"]))
        .foreign_key(["source_id"], "sources", OnDelete::Cascade)
        .check(
            "model_training_source_pages_sha_hex",
            is_hex64("model_sha256"),
        );

    let data_quarantine = TableDef::new("data_quarantine")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("source_id", Type::Text))
        .column(ColumnDef::new("reason", Type::Text))
        .column(ColumnDef::new("metrics", Type::Json).nullable())
        .column(ColumnDef::new("quarantined_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("resolved_at", Type::Timestamp).nullable())
        .column(ColumnDef::new("resolution", Type::Text).nullable())
        .primary_key(["id"])
        .index(
            IndexDef::new("data_quarantine_open_uniq")
                .on(["source_id"])
                .unique()
                .filter(col("resolved_at").is_null()),
        )
        .index(
            IndexDef::new("data_quarantine_open_idx")
                .on(["quarantined_at"])
                .filter(col("resolved_at").is_null()),
        )
        .foreign_key(["source_id"], "sources", OnDelete::Cascade)
        .check(
            "data_quarantine_resolution_check",
            col("resolution")
                .is_null()
                .or(col("resolution").in_list(text_list(&["released", "purged"]))),
        )
        .check(
            "quarantine_resolution_consistent",
            col("resolved_at")
                .is_null()
                .and(col("resolution").is_null())
                .or(col("resolved_at").is_not_null().and(col("resolution").is_not_null())),
        );

    let reports = TableDef::new("reports")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("reporter_user_id", Type::Text))
        .column(ColumnDef::new("target_type", Type::Text))
        .column(ColumnDef::new("target_id", Type::Text))
        .column(ColumnDef::new("reason", Type::Text))
        .column(ColumnDef::new("status", Type::Text).default("open"))
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .primary_key(["id"])
        .index(
            IndexDef::new("reports_status_idx")
                .on(["status", "created_at"])
                .filter(col("status").eq("open")),
        )
        .foreign_key(["reporter_user_id"], "users", OnDelete::Cascade)
        .check(
            "reports_target_type_check",
            col("target_type").in_list(text_list(&["source", "clip", "label"])),
        )
        .check(
            "reports_status_check",
            col("status").in_list(text_list(&["open", "reviewed", "dismissed"])),
        );

    let admin_sessions = TableDef::new("admin_sessions")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("token_hash", Type::Text))
        .column(ColumnDef::new("auth_sub", Type::Text))
        .column(ColumnDef::new("auth_sid", Type::Text))
        .column(ColumnDef::new("username", Type::Text))
        .column(ColumnDef::new("role", Type::Text))
        .column(ColumnDef::new("refresh_token", Type::Text).nullable())
        .column(ColumnDef::new("recheck_at", Type::Timestamp))
        .column(ColumnDef::new("verified_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .column(ColumnDef::new("expires_at", Type::Timestamp))
        .primary_key(["id"])
        .unique("admin_sessions_token_hash_key", ["token_hash"])
        .index(IndexDef::new("admin_sessions_auth_sid_idx").on(["auth_sid"]))
        .index(IndexDef::new("admin_sessions_auth_sub_idx").on(["auth_sub"]))
        .index(IndexDef::new("admin_sessions_expires_at_idx").on(["expires_at"]))
        .check("admin_sessions_token_hash_hex", is_hex64("token_hash"));

    let source_poses = TableDef::new("source_poses")
        .column(ColumnDef::new("source_id", Type::Text))
        .column(ColumnDef::new("engine", Type::Text))
        .column(ColumnDef::new("r2_key", Type::Text))
        .column(ColumnDef::new("sha256", Type::Text))
        .column(ColumnDef::new("frame_count", Type::Int))
        .column(ColumnDef::new("sample_rate", Type::Float))
        .column(ColumnDef::new("created_at", Type::Timestamp).default_now())
        .primary_key(["source_id", "engine"])
        .index(IndexDef::new("source_poses_source_id_idx").on(["source_id"]))
        .foreign_key(["source_id"], "sources", OnDelete::Cascade)
        .check(
            "source_poses_engine_check",
            is_trimmed_nonempty("engine").and(col("engine").length().le(64)),
        )
        .check("source_poses_sha_hex", is_hex64("sha256"))
        .check("source_poses_frame_count_check", col("frame_count").gt(0));

    let source_eval_meta = TableDef::new("source_eval_meta")
        .column(ColumnDef::new("source_id", Type::Text))
        .column(ColumnDef::new("label_name", Type::Text))
        .column(ColumnDef::new("eval_group", Type::Text))
        .column(ColumnDef::new("updated_at", Type::Timestamp).default_now())
        .primary_key(["source_id"])
        .foreign_key(["source_id"], "sources", OnDelete::Cascade)
        .check(
            "source_eval_meta_label_name_check",
            is_trimmed_nonempty("label_name").and(col("label_name").length().le(256)),
        )
        .check(
            "source_eval_meta_eval_group_check",
            is_trimmed_nonempty("eval_group").and(col("eval_group").length().le(64)),
        );

    let eval_draft_clips = TableDef::new("eval_draft_clips")
        .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("source_id", Type::Text))
        .column(ColumnDef::new("start_frame", Type::Int))
        .column(ColumnDef::new("end_frame", Type::Int))
        .column(
            ColumnDef::new("names", Type::list(Type::Text)).default(Value::List(Vec::new())),
        )
        .column(ColumnDef::new("status", Type::Text).default("draft"))
        .column(ColumnDef::new("updated_at", Type::Timestamp).default_now())
        .primary_key(["id"])
        .index(IndexDef::new("eval_draft_clips_source_id_idx").on(["source_id"]))
        .foreign_key(["source_id"], "sources", OnDelete::Cascade)
        .check("eval_draft_clips_start_frame_check", col("start_frame").ge(0))
        .check(
            "eval_draft_clips_frame_order",
            col("end_frame").gt(col("start_frame")),
        )
        .check(
            "eval_draft_clips_status_check",
            col("status").in_list(text_list(&["draft", "confirmed"])),
        );

    vec![
        users,
        sessions,
        consents,
        sources,
        source_attribution,
        clips,
        labels,
        label_taxonomy,
        label_candidates,
        synonym_candidates,
        models,
        model_training_sources,
        model_training_source_pages,
        data_quarantine,
        reports,
        admin_sessions,
        source_poses,
        source_eval_meta,
        eval_draft_clips,
    ]
}

/// Applies the declarative schema and v1 taxonomy seed idempotently under a
/// server-side advisory lock so concurrent starts never race.
pub async fn migrate(db: &Client) -> anyhow::Result<()> {
    let lock = db
        .lock("turnip-farm.migrate")
        .await
        .map_err(|e| anyhow::anyhow!("could not acquire migration lock: {e}"))?;
    let result = apply_schema_and_seed(db).await;
    let _ = lock.unlock().await;
    result
}

async fn apply_schema_and_seed(db: &Client) -> anyhow::Result<()> {
    for table in tables() {
        let name = table.name.clone();
        db.create_table_if_not_exists(table)
            .await
            .map_err(|e| anyhow::anyhow!("create_table_if_not_exists({name}) failed: {e}"))?;
    }
    db.exclusive(|tx| async move {
        for (raw, canonical, version) in SEED_TAXONOMY_V1 {
            tx.insert(
                Insert::into("label_taxonomy")
                    .set("raw", raw)
                    .set("canonical", canonical)
                    .set("taxonomy_version", version)
                    .on_conflict_do_nothing_on("label_taxonomy_raw_version_uniq"),
            )
            .await?;
        }
        Ok::<_, DbError>(())
    })
    .await
    .map_err(|e| anyhow::anyhow!("seeding v1 label_taxonomy failed: {e}"))?;
    Ok(())
}

/// Connects to `DATABASE_URL` (optionally retrying for up to `wait_secs` while
/// a newly started database container initializes) and runs [`migrate`].
pub async fn migrate_url(database_url: &str, wait_secs: u64) -> anyhow::Result<()> {
    let config = parse_config(database_url)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
    let client = loop {
        match Client::connect(config.clone()).await {
            Ok(client) => break client,
            Err(error) => {
                if wait_secs == 0 || tokio::time::Instant::now() >= deadline {
                    return Err(anyhow::anyhow!("{error}"))
                        .context("could not connect to database for migration");
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    };
    migrate(&client).await?;
    client.close();
    Ok(())
}

/// Runs `migrate_url` using `DATABASE_URL` from the process environment.
pub async fn migrate_from_env(wait: bool) -> anyhow::Result<()> {
    let database_url = std::env::var("DATABASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .context("DATABASE_URL is required to run migrations")?;
    migrate_url(&database_url, if wait { 60 } else { 0 }).await
}
