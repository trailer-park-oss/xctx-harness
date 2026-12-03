use anyhow::{Context, Result, bail};
use chrono::{Days, Local};
use clap::{Parser, Subcommand};
use hypo_core::{
    parse, resume,
    search::{self, SessionHit},
    store,
};
use std::os::unix::process::CommandExt;

#[derive(Parser)]
#[command(name = "hypo", about = "Local memory of AI coding sessions")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Index recent transcripts from Cursor, Claude, Codex, Copilot and the harness.
    Sync {
        #[arg(long, default_value_t = 30)]
        days: u64,
    },
    /// Find sessions matching words or a phrase.
    Search {
        #[arg(required = true)]
        query: Vec<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// List the most recent sessions.
    Recent {
        /// Only sessions in this folder (and below).
        #[arg(long)]
        folder: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Resume a session in its original harness (full id or unique prefix).
    Resume { session: String },
}

fn main() -> Result<()> {
    let mut conn = store::open()?;
    match Cli::parse().command {
        Cmd::Sync { days } => {
            let min_day = Local::now().date_naive() - Days::new(days.saturating_sub(1));
            let records = parse::collect(min_day);
            let changed = store::store(&mut conn, &records)?;
            println!(
                "scanned {} records, {changed} new or updated",
                records.len()
            );
        }
        Cmd::Search { query, limit, json } => {
            let hits = search::search(&store::load_all(&conn)?, &query.join(" "), limit);
            print(&hits, json)?;
        }
        Cmd::Recent {
            folder,
            limit,
            json,
        } => {
            let records = match folder {
                Some(folder) => {
                    store::load_folder(&conn, &std::fs::canonicalize(&folder)?.to_string_lossy())?
                }
                None => store::load_all(&conn)?,
            };
            print(&search::search(&records, "", limit), json)?;
        }
        Cmd::Resume { session } => {
            let (source, folder, session) = store::find_session(&conn, &session)?;
            let command = resume::command(&source, &session)?;
            // Cursor stores a slug instead of a path; only enter real directories.
            if folder.starts_with('/') && std::path::Path::new(&folder).is_dir() {
                std::env::set_current_dir(&folder)?;
            }
            eprintln!("{}", command.join(" "));
            let error = std::process::Command::new(&command[0])
                .args(&command[1..])
                .exec();
            bail!("could not start {}: {error}", command[0]);
        }
    }
    Ok(())
}

fn print(hits: &[SessionHit], json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(hits).context("serializing hits")?
        );
        return Ok(());
    }
    for hit in hits {
        let short: String = hit.session.chars().take(8).collect();
        println!(
            "{}  {:<9} {:<22} {:<8}  {}",
            hit.day, hit.source, hit.project, short, hit.title
        );
        if hit.matched != "Recent" {
            println!("    [{}] {}", hit.matched, hit.snippet);
        }
    }
    Ok(())
}
