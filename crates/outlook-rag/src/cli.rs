//! CLI dispatcher preserving 100% compatibility with Python `outlook-rag` subcommands and flags.

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

use crate::attachments;
use crate::embeddings;
use crate::error::{AppError, Result};
use crate::features;
use crate::job_supervisor;
use crate::jobs;
use crate::maintenance;
use crate::mcp_server;
use crate::outlook;
use crate::process_guard;
use crate::search::{self, SearchParams};
use crate::settings;
use crate::storage;
use crate::sync::{self, SyncOptions};
use crate::threads;
use crate::tool_runtime;

#[derive(Parser, Debug)]
#[command(
    name = "outlook-rag",
    version,
    about = "Search and maintain the local Outlook index; no command starts MCP stdio."
)]
pub struct Cli {
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Show index status, counts, coverage, and folder progress
    Status,
    /// Inspect currently connected Outlook stores, folders, and PST/OST paths
    Sources,
    /// Prompt for an API key and save it encrypted with Windows DPAPI
    #[command(name = "set-key")]
    SetKey,
    /// Run a bounded foreground synchronization
    Sync(SyncArgs),
    /// Search indexed mail
    Search(SearchArgs),
    /// Start, inspect or cancel a detached bulk sync
    Job {
        #[command(subcommand)]
        action: JobAction,
    },
    /// Inspect and retry retained failed emails
    Failures {
        #[command(subcommand)]
        action: FailureAction,
    },
    /// Read cached per-folder progress and estimates
    Progress,
    /// Read cached mail in the same conversation
    Thread(ThreadArgs),
    /// Build approximate vector index (ANN)
    Optimize,
    /// Prune unused caches, compact vector versions, and remove stale logs
    Maintain,
    /// Check the saved index without the embedding API
    Doctor,
    /// Rebuild extractive thread documents from cached original mail; no API
    #[command(name = "rebuild-threads")]
    RebuildThreads,
    /// Rebuild search indexes using cached embeddings; no API calls
    #[command(name = "rebuild-vectors")]
    RebuildVectors,
    /// Back up the paired SQLite and vector index to a new directory
    #[command(name = "backup-index")]
    BackupIndex { destination: String },
    /// Restore a backup to a new directory and verify it
    #[command(name = "restore-index")]
    RestoreIndex { source: String, destination: String },

    // Hidden internal worker subcommands
    #[command(name = "_job-worker", hide = true)]
    InternalJobWorker { job_id: String },

    #[command(name = "_job-supervisor", hide = true)]
    InternalJobSupervisor {
        #[arg(long)]
        pipe: Option<String>,
        #[arg(long)]
        authkey: Option<String>,
        #[arg(long)]
        config: PathBuf,
        job_id: String,
    },

    #[command(name = "_tool-worker", hide = true)]
    InternalToolWorker,

    #[command(name = "_attachment-worker", hide = true)]
    InternalAttachmentWorker { path: PathBuf },
}

#[derive(Args, Debug)]
pub struct SyncArgs {
    #[arg(long, num_args = 1..)]
    pub folders: Option<Vec<String>>,
    #[arg(long)]
    pub max_emails: Option<usize>,
    #[arg(long)]
    pub max_total_emails: Option<usize>,
    #[arg(long)]
    pub since_days: Option<u32>,
    #[arg(long)]
    pub reconcile: bool,
    #[arg(long)]
    pub max_seconds: Option<f64>,
    #[arg(long)]
    pub max_scanned: Option<usize>,
}

#[derive(Args, Debug)]
pub struct SearchArgs {
    #[arg(default_value = "")]
    pub query: String,
    #[arg(long, default_value_t = 10)]
    pub limit: usize,
    #[arg(long)]
    pub folder: Option<String>,
    #[arg(long)]
    pub sender: Option<String>,
    #[arg(long)]
    pub since: Option<String>,
    #[arg(long)]
    pub until: Option<String>,
    #[arg(long)]
    pub min_similarity: Option<f64>,
    #[arg(long)]
    pub semantic_only: bool,
    #[arg(long, value_parser = ["semantic", "hybrid", "lexical", "auto", "identifier", "metadata", "thread"])]
    pub mode: Option<String>,
    #[arg(long)]
    pub subject: Option<String>,
    #[arg(long)]
    pub recipient: Option<String>,
    #[arg(long)]
    pub cursor: Option<String>,
    #[arg(long)]
    pub group_by_thread: bool,
    #[arg(long, conflicts_with = "no_has_attachments")]
    pub has_attachments: bool,
    #[arg(long = "no-has-attachments", conflicts_with = "has_attachments")]
    pub no_has_attachments: bool,
    #[arg(long)]
    pub no_deduplicate: bool,
}

#[derive(Subcommand, Debug)]
pub enum JobAction {
    /// Start or reuse a bulk job
    Start {
        #[arg(long, num_args = 1..)]
        folders: Option<Vec<String>>,
        #[arg(long)]
        since_days: Option<i64>,
        #[arg(long)]
        reconcile: bool,
    },
    /// Inspect status of latest or specified job
    Status { job_id: Option<String> },
    /// Request cancellation of latest or specified job
    Cancel { job_id: Option<String> },
}

#[derive(Subcommand, Debug)]
pub enum FailureAction {
    /// List retained sync failures
    List {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        folder: Option<String>,
    },
    /// Retry specific failed mail IDs
    Retry {
        #[arg(required = true, num_args = 1..)]
        mail_ids: Vec<String>,
        #[arg(long, default_value_t = 30.0)]
        max_seconds: f64,
    },
}

#[derive(Args, Debug)]
pub struct ThreadArgs {
    pub mail_id: String,
    #[arg(long, default_value_t = 3)]
    pub before: usize,
    #[arg(long, default_value_t = 3)]
    pub after: usize,
    #[arg(long, default_value_t = 2000)]
    pub max_body_chars: usize,
}

pub async fn run() -> i32 {
    let cli = Cli::parse();
    if let Some(ref cfg_path) = cli.config {
        unsafe {
            std::env::set_var("OUTLOOK_RAG_CONFIG", cfg_path);
        }
    }

    match cli.command {
        None => {
            // Zero-overhead MCP stdio server startup
            match mcp_server::serve(cli.config.as_deref()).await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("MCP server error: {e}");
                    1
                }
            }
        }
        Some(Commands::InternalToolWorker) => tool_runtime::run_tool_worker().await,
        Some(Commands::InternalAttachmentWorker { path }) => attachments::run_worker_main(&path),
        Some(Commands::InternalJobSupervisor {
            pipe,
            authkey,
            config,
            job_id,
        }) => job_supervisor::supervise(&config, &job_id, pipe.as_deref(), authkey.as_deref()),
        Some(Commands::InternalJobWorker { job_id }) => {
            let _ = process_guard::join_job();
            let res: Result<()> = async {
                let mut cfg = settings::load_config_raw(cli.config.as_deref())?;
                embeddings::resolve_config_dimensions(&mut cfg, None).await?;
                crate::diagnostics::append(&cfg, &job_id, "bootstrap_ready", serde_json::Map::new());
                let ol = outlook::connect_live_outlook()?;
                jobs::run_worker(&job_id, &cfg, ol.as_ref()).await
            }
            .await;
            match res {
                Ok(()) => 0,
                Err(err) => {
                    if let Some(cfg_path) = cli.config.as_deref()
                        && let Some(jobs_dir) = cfg_path.parent()
                    {
                        let data_dir = jobs_dir.parent().unwrap_or(jobs_dir);
                        let info = err.diagnostic_info();
                        let mut extra = serde_json::Map::new();
                        if let Some(obj) = info.as_object() {
                            for (k, v) in obj {
                                extra.insert(k.clone(), v.clone());
                            }
                        }
                        crate::diagnostics::append_dir(data_dir, &job_id, "bootstrap_failed", extra);
                        let rec_path = jobs_dir.join(format!("{job_id}.job.json"));
                        if let Ok(raw) = std::fs::read_to_string(&rec_path)
                            && let Ok(Value::Object(mut rec)) = serde_json::from_str::<Value>(&raw)
                        {
                            let st = rec.get("state").and_then(|v| v.as_str()).unwrap_or("");
                            if matches!(st, "starting" | "running" | "waiting") {
                                let ts = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs_f64())
                                    .unwrap_or(0.0);
                                rec.insert("state".into(), Value::String("failed".into()));
                                rec.insert("error_type".into(), Value::String(err.error_type().into()));
                                rec.insert("error_detail".into(), Value::String(err.diagnostic_detail()));
                                rec.insert("updated_at".into(), json!(ts));
                                rec.insert("finished_at".into(), json!(ts));
                                let _ = jobs::atomic_write_json(&rec_path, &Value::Object(rec));
                            }
                        }
                    }
                    1
                }
            }
        }
        Some(cmd) => match dispatch_command(cmd, cli.config.as_deref()).await {
            Ok(val) => {
                match serde_json::to_string_pretty(&val) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("JSON serialization error: {e}");
                        return 1;
                    }
                }
                0
            }
            Err(err) => {
                eprintln!("Error: {err}");
                1
            }
        },
    }
}

async fn dispatch_command(cmd: Commands, config_path: Option<&std::path::Path>) -> Result<Value> {
    match cmd {
        Commands::SetKey => {
            let cfg = settings::load_config_raw(config_path)?;
            if cfg.key_file.is_empty() {
                return Err(AppError::value(
                    "Set key_file in the configuration before running set-key.",
                ));
            }
            let secret = rpassword::prompt_password("Embedding API key (hidden): ")
                .map_err(|e| AppError::Other(format!("Failed to read API key: {e}")))?;
            let secret = secret.trim();
            if secret.is_empty() {
                return Err(AppError::value("API key cannot be empty."));
            }
            let encrypted = settings::dpapi_protect(secret)?;
            let target = PathBuf::from(&cfg.key_file);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&target, encrypted)?;
            Ok(json!({
                "saved": true,
                "key_file": target.to_string_lossy(),
                "encryption": "Windows DPAPI CurrentUser",
            }))
        }
        Commands::Status => {
            let cfg = features::local_config(config_path)?;
            features::status(&cfg).await
        }
        Commands::Sources => {
            let cfg = features::local_config(config_path)?;
            let ol = outlook::connect_live_outlook()?;
            features::sources(&cfg, ol.as_ref())
        }
        Commands::Sync(args) => {
            let mut cfg = settings::load_config_raw(config_path)?;
            let _ = settings::api_key(&cfg)?;
            embeddings::resolve_config_dimensions(&mut cfg, None).await?;
            let ol = outlook::connect_live_outlook()?;
            let opts = SyncOptions {
                folders: args.folders,
                max_emails: args.max_emails,
                since_days: args.since_days,
                reconcile: args.reconcile,
                max_total_emails: args.max_total_emails,
                max_seconds: args.max_seconds,
                max_scanned: args.max_scanned,
            };
            sync::sync(&cfg, opts, ol.as_ref(), Arc::new(|| false)).await
        }
        Commands::Search(args) => {
            if args.semantic_only && args.mode.is_some() {
                return Err(AppError::value("Choose --mode or --semantic-only"));
            }
            let cfg = features::local_config(config_path)?;
            let has_att = if args.has_attachments {
                Some(true)
            } else if args.no_has_attachments {
                Some(false)
            } else {
                None
            };
            let params = SearchParams {
                query: args.query,
                limit: args.limit,
                folder: args.folder,
                sender: args.sender,
                since: args.since,
                until: args.until,
                hybrid: !args.semantic_only,
                group_by_thread: args.group_by_thread,
                min_similarity: args.min_similarity,
                mode: args.mode,
                subject: args.subject,
                recipient: args.recipient,
                cursor: args.cursor,
                has_attachments: has_att,
                deduplicate: !args.no_deduplicate,
            };
            search::search(&cfg, params).await
        }
        Commands::Job { action } => match action {
            JobAction::Start {
                folders,
                since_days,
                reconcile,
            } => {
                let mut cfg = settings::load_config_raw(config_path)?;
                let _ = settings::api_key(&cfg)?;
                embeddings::resolve_config_dimensions(&mut cfg, None).await?;
                let days = since_days.unwrap_or(i64::from(cfg.since_days));
                tool_runtime::start_sync_job_impl(folders.as_deref(), Some(days), reconcile, true)
                    .await
            }
            JobAction::Status { job_id } => tool_runtime::sync_job_status_impl(job_id.as_deref()),
            JobAction::Cancel { job_id } => {
                let cfg = features::local_config(config_path)?;
                jobs::cancel(&cfg, job_id.as_deref())
            }
        },
        Commands::Failures { action } => match action {
            FailureAction::List {
                limit,
                offset,
                folder,
            } => {
                let cfg = features::local_config(config_path)?;
                features::failures(&cfg, limit, offset, folder.as_deref())
            }
            FailureAction::Retry {
                mail_ids,
                max_seconds,
            } => {
                let mut cfg = settings::load_config_raw(config_path)?;
                let _ = settings::api_key(&cfg)?;
                embeddings::resolve_config_dimensions(&mut cfg, None).await?;
                let ol = outlook::connect_live_outlook()?;
                features::retry_failed(&cfg, ol.as_ref(), &mail_ids, max_seconds).await
            }
        },
        Commands::Progress => {
            let cfg = features::local_config(config_path)?;
            features::progress(&cfg)
        }
        Commands::Thread(args) => {
            let cfg = features::local_config(config_path)?;
            features::thread(
                &cfg,
                &args.mail_id,
                args.before,
                args.after,
                args.max_body_chars,
            )
        }
        Commands::Optimize => {
            let cfg = features::local_config(config_path)?;
            maintenance::optimize(&cfg).await
        }
        Commands::Maintain => {
            let cfg = features::local_config(config_path)?;
            maintenance::maintain(&cfg).await
        }
        Commands::Doctor => {
            let cfg = features::local_config(config_path)?;
            storage::doctor(&cfg).await
        }
        Commands::RebuildVectors => {
            let cfg = features::local_config(config_path)?;
            storage::rebuild_vectors(&cfg).await
        }
        Commands::RebuildThreads => {
            let cfg = features::local_config(config_path)?;
            threads::rebuild(&cfg)
        }
        Commands::BackupIndex { destination } => {
            let cfg = features::local_config(config_path)?;
            storage::backup_index(&cfg, &destination).await
        }
        Commands::RestoreIndex {
            source,
            destination,
        } => {
            let cfg = features::local_config(config_path)?;
            storage::restore_index(&cfg, &source, &destination).await
        }
        Commands::InternalJobWorker { .. }
        | Commands::InternalJobSupervisor { .. }
        | Commands::InternalToolWorker
        | Commands::InternalAttachmentWorker { .. } => unreachable!(),
    }
}
