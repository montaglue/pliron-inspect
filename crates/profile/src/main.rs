use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use pliron_profile::{Collector, Import, library::Library};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Attach CPU and GPU recordings to immutable compilations")]
struct Args {
    /// Same library as pliron-inspect-native
    #[arg(long, global = true)]
    library: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}
#[derive(clap::Args)]
struct Input {
    /// Original Crabbit trace, pliron database, IR or PTX
    trace: PathBuf,
    /// Exact executable that ran, or the line-info cubin for an Nsight import
    #[arg(long)]
    binary: PathBuf,
    #[arg(long, value_enum)]
    collector: Collector,
    /// CPU code map or Crabbit .ptx.linemap.json for Nsight Compute
    #[arg(long)]
    map: Option<PathBuf>,
}
#[derive(Subcommand)]
enum Action {
    /// Write a portable recording without opening a library or reading IR
    Capture {
        #[arg(long)]
        binary: PathBuf,
        #[arg(long, value_enum)]
        collector: Collector,
        #[arg(long, short)]
        output: PathBuf,
        #[command(flatten)]
        options: pliron_profile::collect::Options,
    },
    /// Analyze an existing recording and make it available in the desktop app
    Import {
        #[command(flatten)]
        input: Input,
        recording: PathBuf,
    },
    /// Run the workload under the collector, then analyze the recording
    Record {
        /// Exact line-info cubin loaded by the host workload (Nsight Compute only)
        #[arg(long)]
        cubin: Option<PathBuf>,
        #[command(flatten)]
        input: Input,
        #[command(flatten)]
        options: pliron_profile::collect::Options,
    },
    /// Compare a pass with its predecessor and report runtime evidence as JSON
    Analyze {
        trace: PathBuf,
        /// Zero-based pass ordinal. Defaults to the GPU mapping step or last snapshot.
        #[arg(long)]
        step: Option<usize>,
        /// One-based run number as shown in the desktop. Use 0 for IR only.
        #[arg(long)]
        run: Option<usize>,
        #[arg(long)]
        metric: Option<String>,
        /// Rows per ranked list (1 to 100)
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Stream Nsight Compute launch counters as JSON lines, preserving values and units
    Counters {
        trace: PathBuf,
        /// One-based recording number. Defaults to the latest.
        #[arg(long)]
        run: Option<usize>,
        /// One-based launch number
        #[arg(long)]
        launch: Option<usize>,
        /// Substring of the Nsight metric name
        #[arg(long, default_value = "")]
        filter: String,
    },
    /// List attached runs, coverage and analysis diagnostics
    List { trace: PathBuf },
}

fn main() -> Result<()> {
    let args = Args::parse();
    let root = || match args.library {
        Some(path) => Ok(path),
        None => pliron_profile::library_path(),
    };
    let (input, file, temp, expected) = match args.action {
        Action::Capture {
            binary,
            collector,
            output,
            options,
        } => {
            ensure!(!output.exists(), "{} already exists", output.display());
            let parent = output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            let tmp = tempfile::tempdir_in(parent)?;
            let raw = pliron_profile::collect::capture(
                collector,
                &binary,
                &options,
                &tmp.path().canonicalize()?,
            )?;
            std::fs::hard_link(raw, &output)
                .with_context(|| format!("publishing {}", output.display()))?;
            return Ok(());
        }
        Action::Analyze {
            trace,
            step,
            run,
            metric,
            limit,
        } => {
            let mut lib = Library::open(root()?)?;
            let mut build = lib.load(&trace)?;
            if let Some(n) = run {
                ensure!(n <= build.runs.len(), "unknown run {n}");
                build.select_run(n.checked_sub(1));
            }
            if let Some(m) = metric {
                let active = build
                    .run()
                    .context("select a recording to analyze a metric")?;
                ensure!(
                    active.metrics.contains(&m),
                    "no metric {m} in the selected run"
                );
                build.metric = m;
            }
            let report =
                lib.analyze(&build, step.unwrap_or_else(|| build.analysis_step()), limit)?;
            serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
            println!();
            return Ok(());
        }
        Action::Counters {
            trace,
            run,
            launch,
            filter,
        } => {
            let mut lib = Library::open(root()?)?;
            let mut build = lib.load(&trace)?;
            if let Some(n) = run {
                ensure!((1..=build.runs.len()).contains(&n), "unknown run {n}");
                build.select_run(Some(n - 1));
            }
            let active = build.run().context("select an Nsight Compute recording")?;
            return active.write_counters(launch, &filter, std::io::stdout().lock());
        }
        Action::List { trace } => {
            let mut lib = Library::open(root()?)?;
            for run in lib.load(&trace)?.runs {
                println!(
                    "{}\n{}",
                    run.dir.display(),
                    serde_json::to_string_pretty(&run)?
                );
            }
            return Ok(());
        }
        Action::Import { input, recording } => (input, recording, None, None),
        Action::Record {
            mut input,
            options,
            cubin,
        } => {
            let gpu = matches!(input.collector, Collector::Nsight);
            ensure!(
                gpu || cubin.is_none(),
                "--cubin only applies to Nsight Compute"
            );
            ensure!(
                !gpu || input.map.is_none() || cubin.is_some(),
                "supply --cubin for Nsight Compute PTX line maps"
            );
            ensure!(
                input.trace.is_file(),
                "missing compilation {}",
                input.trace.display()
            );
            let expected = (
                pliron_profile::file_digest(&input.trace)?,
                pliron_profile::file_digest(cubin.as_ref().unwrap_or(&input.binary))?,
            );
            let tmp = tempfile::tempdir()?;
            let file = pliron_profile::collect::capture(
                input.collector,
                &input.binary,
                &options,
                tmp.path(),
            )?;
            if let Some(cubin) = cubin {
                input.binary = cubin;
            }
            (input, file, Some(tmp), Some(expected))
        }
    };
    let result = (|| {
        let mut lib = Library::open(root()?)?;
        let build = lib.load(&input.trace)?;
        if let Some((trace, _)) = &expected {
            ensure!(
                *trace == build.compilation_sha256,
                "compilation changed during capture"
            );
        }
        lib.attach_recording(
            &build,
            Import {
                collector: input.collector,
                recording: &file,
                binary: &input.binary,
                map: input.map.as_deref(),
            },
            expected.as_ref().map(|(_, binary)| binary.as_str()),
        )
    })();
    let run = result.with_context(|| {
        if let Some(tmp) = temp {
            let _ = tmp.keep();
        }
        format!("analyzing {}", file.display())
    })?;
    println!(
        "{}\n{}",
        run.dir.display(),
        serde_json::to_string_pretty(&run)?
    );
    Ok(())
}
