use anyhow::{Context, Result, bail};
use chrono::{Days, Local};
use clap::{Parser, Subcommand};
use hypo_core::{
    parse, resume,
    search::{self, SessionHit},
    store::{self, Connection},
    ui::{self, ListOptions},
};
use std::{
    collections::{BTreeMap, HashSet},
    io::{BufRead, IsTerminal, Write},
    os::unix::process::CommandExt,
    time::Instant,
};

#[derive(Parser)]
#[command(
    name = "hypo",
    about = "Local memory of AI coding sessions",
    after_help = "With no command, lists recent sessions in this folder (or everywhere if there are none).\n\n\
Examples:\n  hypo sync                 index the last 30 days\n  hypo search auth bug      find sessions about it\n  \
hypo resume               pick a recent session and continue it\n  hypo resume redis         pick among sessions matching \"redis\""
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Index recent transcripts from Cursor, Claude, Codex, Copilot and the harness.
    Sync {
        #[arg(long, default_value_t = 30)]
        days: u64,
    },
    /// Find sessions matching words or a phrase.
    #[command(visible_alias = "s")]
    Search {
        #[arg(required = true)]
        query: Vec<String>,
        #[arg(long, short = 'n', default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// List the most recent sessions.
    #[command(visible_alias = "ls")]
    Recent {
        /// Only sessions in this folder (and below).
        #[arg(long)]
        folder: Option<String>,
        /// Only sessions in the current folder (and below).
        #[arg(long, short = 'H', conflicts_with = "folder")]
        here: bool,
        #[arg(long, short = 'n', default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Resume a session in its original harness. Takes an id prefix, or words to pick from;
    /// with nothing, pick from recent sessions.
    #[command(visible_alias = "r")]
    Resume { session: Vec<String> },
}

fn main() {
    // `hypo ls | head` should end quietly, not panic on a closed pipe.
    // SAFETY: restoring the default disposition of a signal at startup, before any threads exist.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if let Err(error) = run() {
        eprintln!("{}", ui::failure(&format!("{error:#}")));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut conn = store::open()?;
    match Cli::parse().command {
        None => default_listing(&conn),
        Some(Cmd::Sync { days }) => sync(&mut conn, days),
        Some(Cmd::Search { query, limit, json }) => {
            let query = query.join(" ");
            let hits = search::search(&store::load_all(&conn)?, &query, limit);
            if json {
                return print_json(&hits);
            }
            if hits.is_empty() {
                eprintln!("  No sessions match {}.", ui::bold(&format!("“{query}”")));
                eprintln!(
                    "  {}",
                    ui::dim("Try fewer words, or `hypo sync --days 90` to index more history.")
                );
                return Ok(());
            }
            println!();
            print!("{}", list(&hits, &query, false));
            footer(&hits);
            Ok(())
        }
        Some(Cmd::Recent {
            folder,
            here,
            limit,
            json,
        }) => {
            let folder = match (folder, here) {
                (Some(folder), _) => Some(folder),
                (None, true) => Some(".".to_owned()),
                (None, false) => None,
            };
            let records = match &folder {
                Some(folder) => store::load_folder(&conn, &canonical(folder)?)?,
                None => store::load_all(&conn)?,
            };
            let hits = search::search(&records, "", limit);
            if json {
                return print_json(&hits);
            }
            if hits.is_empty() {
                return empty_index_hint();
            }
            println!();
            print!("{}", list(&hits, "", false));
            footer(&hits);
            Ok(())
        }
        Some(Cmd::Resume { session }) => resume(&conn, &session.join(" ")),
    }
}

/// `hypo` alone: what happened in this folder, falling back to everything.
fn default_listing(conn: &Connection) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let here = search::search(&store::load_folder(conn, &cwd.to_string_lossy())?, "", 8);
    let (hits, scope) = if here.is_empty() {
        (
            search::search(&store::load_all(conn)?, "", 8),
            "everywhere".to_owned(),
        )
    } else {
        (here, ui::tilde(&cwd.to_string_lossy()))
    };
    if hits.is_empty() {
        return empty_index_hint();
    }
    println!();
    println!(
        "  {} {}",
        ui::accent("◆ hypo"),
        ui::dim(&format!("· recent sessions {scope}"))
    );
    println!();
    print!("{}", list(&hits, "", false));
    footer(&hits);
    Ok(())
}

fn sync(conn: &mut Connection, days: u64) -> Result<()> {
    let started = Instant::now();
    let mut spinner =
        ui::Spinner::start(&format!("Reading transcripts from the last {days} days…"));
    let min_day = Local::now().date_naive() - Days::new(days.saturating_sub(1));
    let records = parse::collect(min_day);
    let changed = store::store(conn, &records)?;
    spinner.stop();

    let sessions: HashSet<(&str, &str)> = records
        .iter()
        .map(|r| (r.source.as_str(), r.session.as_str()))
        .collect();
    let mut per_source: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &records {
        *per_source.entry(r.source.as_str()).or_default() += 1;
    }
    let breakdown: Vec<String> = per_source
        .iter()
        .map(|(source, n)| format!("{} {n}", ui::paint(ui::source_color(source), source)))
        .collect();
    println!(
        "  {}",
        ui::success(&format!(
            "Indexed {} messages from {} sessions in {:.1}s, {changed} new",
            records.len(),
            sessions.len(),
            started.elapsed().as_secs_f64()
        ))
    );
    if !breakdown.is_empty() {
        println!("    {}", breakdown.join(&ui::dim(" · ")));
    }
    Ok(())
}

fn resume(conn: &Connection, target: &str) -> Result<()> {
    let target = target.trim();
    let looks_like_id = !target.is_empty()
        && !target.contains(' ')
        && target.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    // Words like "add" look like hex too, so a failed id lookup falls back to search.
    let by_id = looks_like_id.then(|| store::find_session(conn, target));
    let (source, folder, session) = if let Some(Ok(found)) = by_id {
        found
    } else {
        let hits: Vec<SessionHit> = search::search(&store::load_all(conn)?, target, 200)
            .into_iter()
            .filter(|h| resume::supported(&h.source) && !h.session.is_empty())
            .take(9)
            .collect();
        if hits.is_empty() {
            if let Some(Err(error)) = by_id {
                return Err(error);
            }
            if target.is_empty() {
                return empty_index_hint();
            }
            bail!("no resumable session matches “{target}”");
        }
        let hit = pick(&hits, target)?;
        (hit.source.clone(), hit.folder.clone(), hit.session.clone())
    };

    let command = resume::command(&source, &session)?;
    // Cursor stores a slug instead of a path; only enter real directories.
    let enter = folder.starts_with('/') && std::path::Path::new(&folder).is_dir();
    if enter {
        std::env::set_current_dir(&folder)?;
    }
    let code = ui::source_color(&source);
    eprintln!();
    eprintln!(
        "  {} Resuming {} session {}",
        ui::accent("↻"),
        ui::paint(code, &source),
        ui::bold(&ui::short_id(&session))
    );
    let place = if enter {
        format!("  in {}", ui::tilde(&folder))
    } else {
        String::new()
    };
    eprintln!("    {}", ui::dim(&format!("{}{place}", command.join(" "))));
    eprintln!();
    let error = std::process::Command::new(&command[0])
        .args(&command[1..])
        .exec();
    bail!("could not start {}: {error}", command[0]);
}

/// Numbered list on stderr, choice from stdin. Enter alone picks the first row.
fn pick<'a>(hits: &'a [SessionHit], query: &str) -> Result<&'a SessionHit> {
    if !std::io::stdin().is_terminal() {
        bail!("several sessions match; pass an id prefix (see `hypo search`)");
    }
    if hits.len() == 1 {
        return Ok(&hits[0]);
    }
    eprintln!();
    eprint!("{}", list(hits, query, true));
    eprintln!();
    loop {
        eprint!(
            "  {} {} ",
            ui::accent("?"),
            ui::bold(&format!(
                "Resume which session? [1-{}, Enter = 1, q = quit]",
                hits.len()
            ))
        );
        std::io::stderr().flush()?;
        let mut answer = String::new();
        if std::io::stdin().lock().read_line(&mut answer)? == 0 {
            bail!("cancelled");
        }
        match answer.trim() {
            "" => return Ok(&hits[0]),
            "q" | "Q" => bail!("cancelled"),
            choice => match choice.parse::<usize>() {
                Ok(n) if (1..=hits.len()).contains(&n) => return Ok(&hits[n - 1]),
                _ => eprintln!(
                    "  {}",
                    ui::dim(&format!("Type a number from 1 to {}.", hits.len()))
                ),
            },
        }
    }
}

fn list(hits: &[SessionHit], query: &str, numbered: bool) -> String {
    ui::session_list(
        hits,
        &ListOptions {
            query,
            numbered,
            indent: 2,
        },
    )
}

fn footer(hits: &[SessionHit]) {
    let noun = if hits.len() == 1 {
        "session"
    } else {
        "sessions"
    };
    println!();
    println!(
        "  {}",
        ui::dim(&format!(
            "{} {noun} · `hypo resume <id>` to continue · `hypo resume` to pick",
            hits.len()
        ))
    );
}

fn empty_index_hint() -> Result<()> {
    eprintln!("  No sessions indexed yet.");
    eprintln!(
        "  {}",
        ui::dim("Run `hypo sync` to read your Cursor, Claude, Codex and Copilot history.")
    );
    Ok(())
}

fn print_json(hits: &[SessionHit]) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(hits).context("serializing hits")?
    );
    Ok(())
}

fn canonical(folder: &str) -> Result<String> {
    Ok(std::fs::canonicalize(folder)
        .with_context(|| format!("no such folder: {folder}"))?
        .to_string_lossy()
        .into_owned())
}
