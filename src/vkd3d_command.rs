//! Module for invoking [vkd3d-proton](https://github.com/HansKristian-Work/vkd3d-proton) tests.
use crate::parse::ResultParser;
use crate::parse_vkd3d::Vkd3dResultParser;
use crate::timeout::{TimeoutChildStdout, Timer};
use crate::Caselist;
use crate::{runner_thread_index, TestGroups};
use crate::{
    BinaryTest, CaselistResult, FailCounter, SingleBinaryTestCommand, SingleTestCommand,
    SubRunConfig, TestCase, TestCommand, TestConfiguration, TestResult, TestStatus,
};
use anyhow::{bail, Context, Result};
use log::error;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str;
use structopt::StructOpt;

/// Config needed to issue a d3d12 test command
pub struct Vkd3dCommand {
    pub config: TestConfiguration,
    /// Directory containing tests/d3d12 and libs/d3d12
    pub vkd3d_folder: PathBuf,
}

// Common structure for configuring a vkd3d on deqp-runner Suite (multiple Runs)
#[derive(Debug, Deserialize, StructOpt)]
pub struct Vkd3dRunConfig {
    #[structopt(
        long,
        help = "Path to folder containing the VKD3D tests/d3d12 and libs/d3d12 binaries"
    )]
    pub vkd3d_folder: PathBuf,
}

#[derive(Deserialize)]
pub struct Vkd3dTomlConfig {
    #[serde(flatten)]
    pub sub_config: SubRunConfig,

    #[serde(flatten)]
    pub vkd3d_config: Vkd3dRunConfig,
}

fn vkd3d_get_test_list(vkd3d_folder: &Path) -> Result<Vec<String>> {
    let path = vkd3d_folder.join("tests/d3d12");
    let mut command = Command::new(&path);
    let output = command
        .current_dir(vkd3d_folder)
        .args(&["--list-tests".to_string()])
        .output()
        .with_context(|| format!("Running {}", path.display()))?;

    if !output.status.success() {
        error!("stdout: {}", &String::from_utf8_lossy(&output.stdout));
        error!("stderr: {}", &String::from_utf8_lossy(&output.stderr));
        bail!(
            "Failed to collect vkd3d test list from {}: {:?}",
            path.display(),
            output.status
        );
    }

    let tests = str::from_utf8(&output.stdout)?
        .lines()
        .map(str::to_string)
        .collect();
    Ok(tests)
}

fn vkd3d_get_testcase_list(test_folder: &Path) -> Result<Vec<TestCase>> {
    let tests = vkd3d_get_test_list(test_folder)?;
    let binary = test_folder.join("tests/d3d12");
    let binary = binary
        .to_str()
        .with_context(|| format!("converting {} to string", binary.display()))?;

    let mut test_cases: Vec<TestCase> = Vec::new();
    test_cases.try_reserve(tests.len())?;
    for test_name in tests {
        test_cases.push(
            BinaryTest {
                name: test_name.clone(),
                binary: binary.to_owned(),
                args: vec![],
                single_threaded: false,
            }
            .into(),
        );
    }
    Ok(test_cases)
}

impl Vkd3dTomlConfig {
    pub fn test_groups<'d>(&self, vkd3d: &'d Vkd3dCommand) -> Result<TestGroups<'d>> {
        let test_folder = &self.vkd3d_config.vkd3d_folder;
        let tests: Vec<TestCase> =
            vkd3d_get_testcase_list(test_folder).with_context(|| "Collecting VKD3D tests")?;

        vkd3d.test_groups(tests)
    }
}

impl SingleTestCommand for Vkd3dCommand {}
impl SingleBinaryTestCommand for Vkd3dCommand {}

impl TestCommand for Vkd3dCommand {
    fn name(&self) -> &str {
        "VKD3D"
    }

    fn prepare(&self, caselist: &Caselist) -> Result<Command> {
        let test = self.current_test(caselist);

        let shader_cache_path = self
            .config()
            .output_dir
            .canonicalize()
            .context("cache path")?
            .join(format!("t{}.shader_cache", runner_thread_index()?));
        std::fs::create_dir_all(&shader_cache_path).with_context(|| {
            format!("creating shader cache dir {}", shader_cache_path.display())
        })?;

        let mut command = Command::new(test.binary.clone());
        command
            .current_dir(&self.vkd3d_folder)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .envs(self.config.env.iter())
            .env("VKD3D_SHADER_CACHE_PATH", shader_cache_path)
            .env("VKD3D_TEST_MATCH", &test.name);

        Ok(command)
    }

    fn handle_exit_status(&self, some_code: Option<i32>, some_result: Option<&mut TestResult>) {
        // Consider it a crash if a test exits with code 0 without printing the
        // status line.
        if let (Some(0), Some(result)) = (some_code, some_result) {
            if ![TestStatus::Pass, TestStatus::Skip].contains(&result.status) {
                result.status = TestStatus::Crash;
            }
        }
    }

    fn parse_results(
        &self,
        caselist: &Caselist,
        stdout: TimeoutChildStdout,
        timer: Option<Timer>,
        fail_counter: Option<FailCounter>,
    ) -> Result<CaselistResult> {
        let test = self.current_test(caselist);
        let parser = Vkd3dResultParser::new(&test.name);
        parser.parse_with_timer(stdout, timer, fail_counter)
    }

    fn config(&self) -> &TestConfiguration {
        &self.config
    }

    fn log_stderr(&self) -> bool {
        false
    }
}
