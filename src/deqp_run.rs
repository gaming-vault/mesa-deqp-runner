use super::{parse_deqp, DeqpStatus, Run};
use anyhow::{Context, Result};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use std::collections::HashMap;
use std::fs::File;
use std::io::prelude::*;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[derive(Debug, Clone, Copy)]
pub enum RunnerStatus {
    Pass,
    Fail,
    Skip,
    Crash,
    Warn,
    Missing,
}

pub struct RunnerThreadState<'a> {
    pub caselist_id: u32,
    pub run_id: u32,
    pub options: &'a Run,
}

fn write_caselist_file(filename: &Path, tests: &Vec<String>) -> Result<()> {
    let file = File::create(filename)
        .with_context(|| format!("creating temp caselist file {}", filename.display()))?;
    let mut file = BufWriter::new(file);

    for test in tests {
        file.write(test.as_bytes())
            .context("writing temp caselist")?;
        file.write(b"\n").context("writing temp caselist")?;
    }
    Ok(())
}

fn add_filename_arg(args: &mut Vec<String>, arg: &str, path: &Path) -> Result<()> {
    args.push(format!(
        "{}={}",
        arg,
        path.to_str()
            .with_context(|| format!("filename to utf8 for {}", path.display()))?
    ));
    Ok(())
}

pub fn thread_file_path(thread: &RunnerThreadState, suffix: &str) -> Result<PathBuf> {
    // deqp must be run from its directory, so make sure all the filenames we pass in are absolute.
    let output_dir = thread.options.output_dir.canonicalize()?;

    Ok(output_dir.join(format!("c{}.{}", thread.caselist_id, suffix)))
}

pub fn split_tests_to_groups(mut test_names: Vec<String>) -> Vec<(u32, Vec<String>)> {
    // Shuffle the test groups using a deterministic RNG so that every run gets the same shuffle.
    test_names.shuffle(&mut StdRng::from_seed([0x3bu8; 32]));

    // Make test groups of 128 tests, or 1/32nd of the remaining tests once we near completion.
    let mut test_groups: Vec<(u32, Vec<String>)> = Vec::new();
    let mut remaining = test_names.len();
    let mut i = 0u32;
    while remaining != 0 {
        let group_len = usize::min(usize::max(remaining / 32, 1), 128);
        remaining -= group_len;
        let mut group = test_names.split_off(remaining);
        // Sort the caselists within test groups.  dEQP runs tests in sorted order, and when one
        // is debugging a failure in one case in a caselist, it can be nice to be able to easily trim
        // all of the caselist appearing after the failure, to reduce runtime.
        group.sort();
        test_groups.push((i, group));
        i += 1;
    }

    test_groups
}

// Does a single run of dEQP and returns results for the tests given
pub fn deqp_run(
    thread: &RunnerThreadState,
    tests: Vec<String>,
) -> Result<HashMap<String, RunnerStatus>> {
    let caselist_path =
        thread_file_path(&thread, format!("r{}.caselist.txt", thread.run_id).as_str())?;
    let qpa_path = thread_file_path(&thread, format!("r{}.qpa", thread.run_id).as_str())?;
    let cache_path = thread_file_path(&thread, "shader_cache")?;

    write_caselist_file(&caselist_path, &tests)?;

    let mut args: Vec<String> = Vec::new();

    add_filename_arg(&mut args, "--deqp-caselist-file", &caselist_path)?;
    add_filename_arg(&mut args, "--deqp-log-filename", &qpa_path)?;
    args.push("--deqp-log-flush=disable".to_string());

    // The shader cache is not multiprocess safe, use one per
    // thread.  However, since we're spawning lots of separate dEQP
    // runs, disable truncation (which would otherwise mean we only
    // get caching within a single run_block(), which is pretty
    // small).
    add_filename_arg(&mut args, "--deqp-shadercache-filename", &cache_path)?;
    args.push("--deqp-shadercache-truncate=disable".to_string());

    // Add on the user's specified deqp arguments.
    for arg in &thread.options.deqp_args {
        args.push(arg.clone());
    }

    let mut child = Command::new(&thread.options.deqp)
        .current_dir(thread.options.deqp.parent().unwrap_or(Path::new("/")))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .args(args)
        .spawn()
        .with_context(|| format!("Failed to spawn {}", &thread.options.deqp.display()))?;

    let stdout = BufReader::new(child.stdout.as_mut().context("opening stdout")?);
    let deqp_results = parse_deqp::parse_deqp_results(stdout).context("parsing results")?;

    child.wait().context("Waiting for process to terminate")?;

    let stderr = BufReader::new(child.stderr.as_mut().context("opening stderr")?);
    for line in stderr.lines() {
        println!("dEQP error: {}", line?);
    }

    let mut runner_results = HashMap::new();

    for test in deqp_results {
        let status = match test.status {
            DeqpStatus::Pass => RunnerStatus::Pass,
            DeqpStatus::Fail => RunnerStatus::Fail,
            DeqpStatus::NotSupported => RunnerStatus::Skip,
            DeqpStatus::Crash => RunnerStatus::Crash,
            DeqpStatus::CompatibilityWarning | DeqpStatus::QualityWarning => RunnerStatus::Warn,
        };

        runner_results.insert(test.name, status);
    }
    for test in &tests {
        if !runner_results.contains_key(test) {
            runner_results.insert(test.clone(), RunnerStatus::Missing);
        }
    }

    Ok(runner_results)
}
