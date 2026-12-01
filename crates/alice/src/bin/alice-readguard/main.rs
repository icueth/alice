//! `alice-readguard`: the synthetic corpus and before/after comparator of the read-guard design
//! (§4), the acceptance gate of every read-guard step. See docs/read-guard-bench.md.
//!
//! All data is synthetic and lives in temporary directories; nothing here reads a real store,
//! a server or a captured session.

mod compare;
mod corpus;
mod expect;
mod fakejudge;
mod gate;
mod runner;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(
    name = "alice-readguard",
    about = "Read-guard corpus, runner and comparator"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write the generated corpus as JSON (it holds made-up credentials: keep it under /tmp).
    Corpus {
        #[arg(long, default_value_t = corpus::DEFAULT_SEED)]
        seed: u64,
        #[arg(long)]
        out: PathBuf,
    },
    /// Load the corpus into a new store with `bin` (the store's home and repos go in `store`).
    Seed {
        #[arg(long)]
        bin: PathBuf,
        #[arg(long)]
        store: PathBuf,
        #[arg(long, default_value_t = corpus::DEFAULT_SEED)]
        seed: u64,
        /// The directory holding the downloaded embedding model (default ~/.alice/models).
        #[arg(long)]
        models: Option<PathBuf>,
    },
    /// Run every query and path with `bin` on a fresh copy of a seeded store; write the record.
    Run {
        #[arg(long)]
        bin: PathBuf,
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// A setting for this run, `key=value` (TOML value), e.g. `gate.related="fenced"`.
        #[arg(long = "set")]
        set: Vec<String>,
        /// Apply the A2 marks (people's labels, project marks) before recording: a gate-on run.
        #[arg(long)]
        marks: bool,
        /// With the marks, mark the "by project" group's project `outside --hide-titles`
        /// instead of `outside` (implies `--marks`).
        #[arg(long)]
        marks_hidden: bool,
        /// Timed repeats of every call after the recording pass.
        #[arg(long, default_value_t = DEFAULT_REPEATS)]
        repeats: usize,
        #[arg(long)]
        models: Option<PathBuf>,
    },
    /// Mode (a) or (b): two runs side by side, each on its own copy of the seeded store, every
    /// call made on both in alternating order (machine load falls on both alike). Two binaries
    /// (`--after-bin`), or one binary with different settings (`--before-set`, `--after-set`).
    Pair {
        #[arg(long)]
        bin: PathBuf,
        /// The binary of the after run (default: `--bin`).
        #[arg(long)]
        after_bin: Option<PathBuf>,
        #[arg(long)]
        store: PathBuf,
        /// Settings of the before run, `key=value` (TOML value).
        #[arg(long = "before-set")]
        before_set: Vec<String>,
        /// Settings of the after run, `key=value` (TOML value).
        #[arg(long = "after-set")]
        after_set: Vec<String>,
        /// Apply the A2 marks to the after run before recording (the before run gets none).
        #[arg(long)]
        after_marks: bool,
        /// With the after run's marks, mark the "by project" group's project
        /// `outside --hide-titles` instead of `outside` (implies `--after-marks`).
        #[arg(long)]
        after_marks_hidden: bool,
        #[arg(long)]
        out_before: PathBuf,
        #[arg(long)]
        out_after: PathBuf,
        #[arg(long, default_value_t = DEFAULT_REPEATS)]
        repeats: usize,
        #[arg(long)]
        models: Option<PathBuf>,
    },
    /// The numbers of one run: hit@k, latency, tokens, cross-project related rows.
    Report { run: PathBuf },
    /// Compare two runs row by row (§4.2); exits 1 when a judged row fails.
    Compare {
        before: PathBuf,
        after: PathBuf,
        /// Write the rows as JSON here too.
        #[arg(long)]
        json: Option<PathBuf>,
        /// Extra pattern that stands for a credential in an answer (a gate's reference form).
        #[arg(long = "credential-ref")]
        credential_ref: Vec<String>,
        /// The after run is not expected to fence related memories (the baseline against
        /// itself): its cross-project entity rows are reported, not judged.
        #[arg(long)]
        no_fence: bool,
        /// The seeded store both runs were made on: a chat in `global` is then judged per
        /// related row by the result it comes from (design §2.9), not by the top-three projects.
        #[arg(long)]
        store: Option<PathBuf>,
    },
}

const DEFAULT_REPEATS: usize = 5;

fn judge_key(seed: u64) -> String {
    // Only has to be a key the daemon accepts; it goes to the local fake judge.
    let mut rng = corpus::Rng::new(seed ^ 0xFA4E);
    format!("fakejudge{}", rng.hex(24))
}

fn read_manifest(store: &Path) -> Result<runner::Manifest> {
    Ok(serde_json::from_slice(
        &std::fs::read(store.join("manifest.json"))
            .with_context(|| format!("{} holds no seeded store", store.display()))?,
    )?)
}

fn models_dir(m: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(m) = m {
        return Ok(m);
    }
    let home = std::env::var_os("HOME").context("HOME is not set; pass --models")?;
    Ok(PathBuf::from(home).join(".alice").join("models"))
}

/// The marks a run applies: none, §4.1's, or §4.1's with the project `outside --hide-titles`.
fn profile(marks: bool, hidden: bool) -> Option<gate::Profile> {
    if hidden {
        Some(gate::Profile::HideTitles)
    } else {
        marks.then_some(gate::Profile::Plain)
    }
}

fn read_run(p: &Path) -> Result<runner::Run> {
    serde_json::from_slice(
        &std::fs::read(p).with_context(|| format!("cannot read {}", p.display()))?,
    )
    .with_context(|| format!("{} is not a run record", p.display()))
}

fn absolute(p: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(p)?)
}

fn main() -> Result<()> {
    alice_daemon::install_tls();
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    match cli.cmd {
        Cmd::Corpus { seed, out } => {
            std::fs::write(&out, serde_json::to_vec_pretty(&corpus::generate(seed))?)?;
            eprintln!("wrote {}", out.display());
        }
        Cmd::Seed {
            bin,
            store,
            seed,
            models,
        } => {
            let c = corpus::generate(seed);
            let m = rt.block_on(runner::seed(
                &absolute(&bin)?,
                &absolute(&store)?,
                &models_dir(models)?,
                &c,
            ))?;
            eprintln!(
                "seeded {} memories and {} raw sources into {} with alice {}",
                m.ids.len(),
                m.sources.len(),
                store.display(),
                m.seeded_version
            );
        }
        Cmd::Run {
            bin,
            store,
            out,
            set,
            marks,
            marks_hidden,
            repeats,
            models,
        } => {
            let store = absolute(&store)?;
            let c = corpus::generate(read_manifest(&store)?.seed);
            let models = models_dir(models)?;
            let run = rt.block_on(async {
                let port = fakejudge::serve().await?;
                let p = runner::prepare(
                    &absolute(&bin)?,
                    &store,
                    &models,
                    &c,
                    &set,
                    repeats,
                    port,
                    &judge_key(c.seed),
                    profile(marks, marks_hidden),
                )
                .await?;
                let mut ps = vec![p];
                let mut runs = runner::run_all(&mut ps, &c, repeats).await?;
                for p in ps {
                    p.finish().await?;
                }
                anyhow::Ok(runs.remove(0))
            })?;
            std::fs::write(&out, serde_json::to_vec(&run)?)?;
            print!("{}", compare::report(&c, &run));
            eprintln!("wrote {}", out.display());
        }
        Cmd::Pair {
            bin,
            after_bin,
            store,
            before_set,
            after_set,
            after_marks,
            after_marks_hidden,
            out_before,
            out_after,
            repeats,
            models,
        } => {
            let store = absolute(&store)?;
            let c = corpus::generate(read_manifest(&store)?.seed);
            let models = models_dir(models)?;
            let before_bin = absolute(&bin)?;
            let after_bin = absolute(&after_bin.unwrap_or(bin))?;
            let runs = rt.block_on(async {
                let port = fakejudge::serve().await?;
                let key = judge_key(c.seed);
                let b = runner::prepare(
                    &before_bin,
                    &store,
                    &models,
                    &c,
                    &before_set,
                    repeats,
                    port,
                    &key,
                    None,
                )
                .await?;
                let a = runner::prepare(
                    &after_bin,
                    &store,
                    &models,
                    &c,
                    &after_set,
                    repeats,
                    port,
                    &key,
                    profile(after_marks, after_marks_hidden),
                )
                .await?;
                let mut ps = vec![b, a];
                let runs = runner::run_all(&mut ps, &c, repeats).await?;
                for p in ps {
                    p.finish().await?;
                }
                anyhow::Ok(runs)
            })?;
            std::fs::write(&out_before, serde_json::to_vec(&runs[0])?)?;
            std::fs::write(&out_after, serde_json::to_vec(&runs[1])?)?;
            println!("== before\n{}", compare::report(&c, &runs[0]));
            println!("== after\n{}", compare::report(&c, &runs[1]));
            let o = compare::Options {
                graph: Some(compare::Graph::load(&store)?),
                ..Default::default()
            };
            let rows = compare::compare(&c, &runs[0], &runs[1], &o)?;
            print!("{}", compare::render(&rows));
            eprintln!("wrote {} and {}", out_before.display(), out_after.display());
        }
        Cmd::Report { run } => {
            let run = read_run(&run)?;
            let c = corpus::generate(run.meta.manifest.seed);
            print!("{}", compare::report(&c, &run));
        }
        Cmd::Compare {
            before,
            after,
            json,
            credential_ref,
            no_fence,
            store,
        } => {
            let (b, a) = (read_run(&before)?, read_run(&after)?);
            let c = corpus::generate(b.meta.manifest.seed);
            let mut o = compare::Options {
                fence_expected: !no_fence,
                graph: store
                    .map(|s| compare::Graph::load(&absolute(&s)?))
                    .transpose()?,
                ..Default::default()
            };
            for r in credential_ref {
                o.credential_refs.push(regex::Regex::new(&r)?);
            }
            let rows = compare::compare(&c, &b, &a, &o)?;
            println!("before: {}\n after: {}\n", b.meta.bin, a.meta.bin);
            print!("{}", compare::render(&rows));
            if let Some(p) = json {
                std::fs::write(p, serde_json::to_vec_pretty(&rows)?)?;
            }
            if rows.iter().any(|r| r.verdict == compare::Verdict::Fail) {
                bail!("a judged row failed");
            }
        }
    }
    Ok(())
}
