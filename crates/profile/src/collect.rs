//! Optional workload collection adapters.
use super::*;
use std::{ffi::OsString, io::Write, process::Command};

#[derive(clap::Args)]
pub struct Options {
    /// perf event list, including any PMU-specific modifiers
    #[arg(long, default_value = "cycles:u,instructions:u")]
    events: String,
    #[arg(long, default_value_t = 100003)]
    period: u64,
    /// Additional perf options, e.g. --perf-arg=-b
    #[arg(long)]
    perf_arg: Vec<OsString>,
    /// Nsight Compute section set
    #[arg(long, default_value = "detailed")]
    ncu_set: String,
    /// Extra ncu argument, repeat for separate tokens (e.g. --ncu-arg=--launch-count=1)
    #[arg(long)]
    ncu_arg: Vec<OsString>,
    /// Workload arguments after --
    #[arg(last = true)]
    args: Vec<OsString>,
}

fn execute(cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("launching {:?}", cmd.get_program()))?;
    ensure!(
        status.success(),
        "{:?} exited with {status}",
        cmd.get_program()
    );
    Ok(())
}

pub fn capture(which: Collector, binary: &Path, options: &Options, dir: &Path) -> Result<PathBuf> {
    let binary = binary.canonicalize()?;
    let out = dir.join("capture");
    match which {
        Collector::Perf | Collector::Stat => {
            let mut cmd = Command::new("perf");
            cmd.env("LC_ALL", "C");
            if matches!(which, Collector::Perf) {
                ensure!(options.period > 0, "period must be positive");
                cmd.args([
                    "record",
                    "--call-graph",
                    "fp",
                    "--sample-cpu",
                    "--period",
                    "-c",
                ])
                .arg(options.period.to_string());
            } else {
                cmd.args(["stat", "--no-big-num", "-x", ";"]);
            }
            execute(
                cmd.args(["-e", &options.events])
                    .args(&options.perf_arg)
                    .arg("-o")
                    .arg(&out)
                    .arg("--")
                    .arg(binary)
                    .args(&options.args),
            )?;
        }
        Collector::Nsight => {
            let report = out.with_extension("ncu-rep");
            execute(
                Command::new("ncu")
                    .env("LC_ALL", "C")
                    .args([
                        "--config-file",
                        "off",
                        "--set",
                        &options.ncu_set,
                        "--import-source",
                        "yes",
                    ])
                    .args(&options.ncu_arg)
                    .arg("--export")
                    .arg(&report)
                    .arg("--")
                    .arg(binary)
                    .args(&options.args),
            )?;
            ensure!(
                report.is_file(),
                "ncu produced no .ncu-rep file. Check launch filters and GPU counter permissions"
            );
            return Ok(report);
        }
        Collector::Heaptrack => {
            execute(
                Command::new("heaptrack")
                    .arg("-o")
                    .arg(&out)
                    .arg(binary)
                    .args(&options.args),
            )?;
            return ["zst", "gz"]
                .into_iter()
                .map(|ext| out.with_extension(ext))
                .find(|p| p.is_file())
                .context("Heaptrack produced no .zst or .gz recording");
        }
        Collector::Ebpf => capture_bpf(&binary, options, dir, &out)?,
    }
    Ok(out)
}

#[cfg(unix)]
fn capture_bpf(binary: &Path, options: &Options, dir: &Path, out: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // The child execs the workload in place so cpid also covers all its threads.
    let launcher = dir.join("workload");
    let mut cmd = Command::new("bpftrace");
    let mut script = String::from("#!/bin/sh\nexec \"$PLIRON_TARGET\"");
    cmd.env("PLIRON_TARGET", binary);
    for (i, arg) in options.args.iter().enumerate() {
        cmd.env(format!("PLIRON_ARG_{i}"), arg);
        script.push_str(&format!(" \"$PLIRON_ARG_{i}\""));
    }
    fs::write(&launcher, script)?;
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
    let data = dir.join("events");
    let digest = file_digest(binary)?;
    execute(
        cmd.env("BPFTRACE_CPP_DEMANGLE", "0")
            .args(["-q", "-o"])
            .arg(&data)
            .arg("-c")
            .arg(format!("/bin/sh {}", launcher.display()))
            .arg("-e")
            .arg(include_str!("scheduler.bt")),
    )?;
    let mut result = File::create(out)?;
    writeln!(result, "pliron-ebpf 1 monotonic {digest}")?;
    io::copy(&mut File::open(data)?, &mut result)?;
    Ok(())
}
#[cfg(not(unix))]
fn capture_bpf(_: &Path, _: &Options, _: &Path, _: &Path) -> Result<()> {
    anyhow::bail!("bpftrace capture requires Linux")
}
