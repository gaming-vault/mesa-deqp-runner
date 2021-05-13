use super::*;
use ::deqp_runner::{RunnerResults, RunnerStatus};
use anyhow::{Context, Result};
use std::process::{Command, Stdio};

/// Builder for a mocked piglit-runner invocation
#[derive(Default)]
struct PiglitMock {
    baseline: Vec<String>,
    skips: Vec<String>,
    flakes: Vec<String>,
}

pub fn temp_piglit<S: AsRef<str>>(runner: &str, tests: Vec<S>) -> Result<tempfile::TempDir> {
    let temp_dir = tempfile::tempdir().context("Creating output dir")?;

    let tests_dir = temp_dir.path().join("tests");
    std::fs::create_dir(&tests_dir).context("creating tests")?;

    let mut profile = std::fs::File::create(tests_dir.join("test_profile.xml"))
        .context("creating temp profile")?;

    || -> Result<()> {
        writeln!(profile, "<?xml version='1.0' encoding='utf-8'?>")?;
        writeln!(profile, "<PiglitTestList>")?;

        for test in tests {
            writeln!(profile, r#"  <Test type="gl" name="{name}">"#, name=test.as_ref())?;
            writeln!(profile, r#"    <option name="command" value="['{runner}', 'mock-piglit', '{name}', '--']" type="gl"/>"#, runner=runner, name=test.as_ref())?;
            writeln!(profile, r#"    <option name="run_concurrent" value="True"/>"#)?;
            writeln!(profile, "  </Test>")?;
        }
        writeln!(profile, "</PiglitTestList>")?;
        Ok(())
    }().context("writing profile")?;

    Ok(temp_dir)
}

impl PiglitMock {
    pub fn new() -> PiglitMock {
        Default::default()
    }

    pub fn run<S: AsRef<str>>(&self, tests: Vec<S>) -> Result<RunnerCommandResult> {
        let output_dir = tempfile::tempdir().context("Creating output dir")?;

        // Get the location of our piglit-runner binary from rustc
        let piglit_runner = env!("CARGO_BIN_EXE_piglit-runner");

        let piglit_dir =
            temp_piglit(&piglit_runner, tests).context("creating temporary piglit profile")?;

        let mut cmd = Command::new(&piglit_runner);
        let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = child.arg("run");

        let child = child.arg("--profile");
        let child = child.arg("test_profile");

        let child = child.arg("--piglit-folder");
        let child = child.arg(piglit_dir.path());

        let child = child.arg("--output");
        let child = child.arg(output_dir.path());

        let child = child.arg("--timeout");
        let child = child.arg("1");

        #[allow(unused_variables)]
        let baseline_file = if !self.baseline.is_empty() {
            let baseline_file = lines_tempfile(&self.baseline).context("baseline file")?;

            child.arg("--baseline");
            child.arg(&baseline_file);

            Some(baseline_file)
        } else {
            None
        };

        #[allow(unused_variables)]
        let skips_file = if !self.skips.is_empty() {
            let skips_file = lines_tempfile(&self.skips).context("skips file")?;

            child.arg("--skips");
            child.arg(&skips_file);

            Some(skips_file)
        } else {
            None
        };

        #[allow(unused_variables)]
        let flakes_file = if !self.flakes.is_empty() {
            let flakes_file = lines_tempfile(&self.flakes).context("flakes file")?;

            child.arg("--flakes");
            child.arg(&flakes_file);

            Some(flakes_file)
        } else {
            None
        };

        let output = child
            .spawn()
            .with_context(|| format!("Spawning {:?}", piglit_runner))?
            .wait_with_output()
            .context("waiting for deqp-runner")?;

        let results_path = output_dir.path().to_owned().join("results.csv");
        let results = std::fs::File::open(&results_path)
            .with_context(|| format!("opening {:?}", &results_path))
            .and_then(|mut f| RunnerResults::from_csv(&mut f).context("reading results.csv"));

        // Debug knob, flip it to save the output dirs so you can look into why things failed.
        if false {
            piglit_dir.into_path();
            output_dir.into_path();
        } else {
            piglit_dir.close().context("deleting temp piglit dir")?;
            output_dir.close().context("deleting temp output dir")?;
        }

        Ok(RunnerCommandResult {
            status: output.status,
            stdout: String::from_utf8(output.stdout).context("UTF-8 of stdout")?,
            stderr: String::from_utf8(output.stderr).context("UTF-8 of stderr")?,
            results,
        })
    }

    pub fn with_baseline<S>(&mut self, baseline: S) -> &mut PiglitMock
    where
        S: AsRef<str>,
    {
        for line in baseline.as_ref().lines() {
            self.baseline.push(line.to_string());
        }
        self
    }

    pub fn with_skips<S>(&mut self, skips: S) -> &mut PiglitMock
    where
        S: AsRef<str>,
    {
        for line in skips.as_ref().lines() {
            self.skips.push(line.to_string());
        }
        self
    }

    pub fn with_flakes<S>(&mut self, flakes: S) -> &mut PiglitMock
    where
        S: AsRef<str>,
    {
        for line in flakes.as_ref().lines() {
            self.flakes.push(line.to_string());
        }
        self
    }
}

fn result_status<S: AsRef<str>>(results: &RunnerResults, test: S) -> RunnerStatus {
    results.tests.get(test.as_ref()).unwrap().status
}

#[test]
fn many_passes() {
    let mut tests = Vec::new();
    for i in 0..1000 {
        tests.push(format!("piglit@{}@pass", i));
    }

    let result = PiglitMock::new().run(tests).unwrap();
    assert_eq!(result.stderr, "");
    assert_eq!(result.status.code(), Some(0));
    assert!(result.stdout.contains("Pass: 1000"));
    assert_eq!(result.results.unwrap().result_counts.pass, 1000);
}
