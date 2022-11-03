use crate::parse::{CaselistResult, ResultParser};
use crate::parse_skqp::{
    skqp_exec_test_name, skqp_parse_testcases, skqp_parse_testlist_file, SkqpResultParser,
    SkqpTestFile,
};
use crate::timeout::{TimeoutChildStdout, Timer};
use crate::{runner_results::*, SubRunConfig, TestConfiguration};
use crate::{SingleNamedTestCommand, SingleTestCommand, TestCase, TestCommand};
use anyhow::{Context, Result};
use log::*;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{fs, str};
use structopt::StructOpt;

pub struct SkqpCommand {
    pub skqp: PathBuf,
    pub config: TestConfiguration,
    pub skqp_folder: PathBuf,
}

// Common structure for configuring a skqp on deqp-runner Suite (multiple Runs)
#[derive(Debug, Deserialize, StructOpt)]
pub struct SkqpRunConfig {
    #[structopt(long, help = "path to folder containing the skqp assets")]
    pub skqp_folder: PathBuf,
    #[structopt(long, help = "list of backends to run tests, ex: gl,gles,vk")]
    pub skqp_backends: String,
}

#[derive(Deserialize)]
pub struct SkqpTomlConfig {
    pub skqp: PathBuf,

    pub caselist_rendertests: Option<PathBuf>,
    pub caselist_unittests: Option<PathBuf>,

    #[serde(flatten)]
    pub sub_config: SubRunConfig,

    #[serde(flatten)]
    pub skqp_config: SkqpRunConfig,
}

fn skqp_get_test_list(
    caselists_rendertests: &Option<PathBuf>,
    caselists_unittests: &Option<PathBuf>,
    test_folder: &Path,
    backends: &str,
) -> Result<Vec<TestCase>> {
    let unittests_file;
    let rendertests_file;
    let mut test_list = Vec::new();

    if let Some(cl_rendertests) = caselists_rendertests {
        let testfile_path = test_folder
            .join("skqp")
            .join(SkqpTestFile::RenderTest.to_string());
        // skqp requires the render test list file on the skqp folder under the name rendertests.txt
        if *cl_rendertests != testfile_path {
            fs::copy(cl_rendertests, &testfile_path)
                .with_context(|| format!("copying {:?}", testfile_path))?;
        }

        rendertests_file = std::fs::read_to_string(&testfile_path)
            .with_context(|| format!("reading {:?}", testfile_path))?;
        test_list.extend(skqp_parse_testlist_file(&rendertests_file)?);
    }

    if let Some(cl_unittests) = caselists_unittests {
        let testfile_path = test_folder
            .join("skqp")
            .join(SkqpTestFile::UnitTest.to_string());
        // skqp requires the unit test list file on the skqp folder under the name unittests.txt
        if *cl_unittests != testfile_path {
            fs::copy(cl_unittests, &testfile_path)
                .with_context(|| format!("copying {:?}", testfile_path))?;
        }

        unittests_file = std::fs::read_to_string(&testfile_path)
            .with_context(|| format!("reading {:?}", testfile_path))?;
        test_list.extend(skqp_parse_testlist_file(&unittests_file)?);
    }

    let test_list = skqp_parse_testcases(test_list, backends)?;
    Ok(test_list)
}

impl SkqpTomlConfig {
    pub fn test_groups<'d>(
        &self,
        skqp: &'d SkqpCommand,
        filters: &[String],
    ) -> Result<Vec<(&'d dyn TestCommand, Vec<TestCase>)>> {
        let test_folder = &self.skqp_config.skqp_folder;
        let backends = &self.skqp_config.skqp_backends;

        let tests: Vec<TestCase> = skqp_get_test_list(
            &self.caselist_rendertests,
            &self.caselist_unittests,
            test_folder,
            backends,
        )
        .with_context(|| "Collecting skqp tests")?;

        let groups = skqp.test_groups(&self.sub_config, filters, tests)?;

        Ok(groups)
    }
}

#[derive(Debug, Eq, PartialEq, Clone)]
pub struct SkqpTest {
    pub name: String,
}

impl SkqpCommand {
    fn skqp_output_dir_path(
        &self,
        test_name: &str,
        caselist_state: &CaselistState,
    ) -> Result<PathBuf> {
        Ok(self.config.output_dir.join(format!(
            "{}.c{}.r{}",
            test_name, caselist_state.caselist_id, caselist_state.run_id
        )))
    }
}

impl SingleTestCommand for SkqpCommand {}
impl SingleNamedTestCommand for SkqpCommand {}

impl TestCommand for SkqpCommand {
    fn name(&self) -> &str {
        "Skqp"
    }

    fn prepare(&self, caselist_state: &CaselistState, tests: &[&TestCase]) -> Result<Command> {
        let test = self.current_test(tests);

        let test_output_dir = self.skqp_output_dir_path(test, caselist_state)?;
        fs::create_dir_all(test_output_dir.to_str().unwrap())?;

        let mut command = Command::new(&self.skqp);
        command
            .current_dir(&self.skqp_folder)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .args(vec![
                self.skqp_folder.to_str().unwrap(),
                test_output_dir.canonicalize()?.to_str().unwrap(),
                &skqp_exec_test_name(test),
            ])
            .envs(self.config.env.iter());

        debug!("Begin test {}", test);
        Ok(command)
    }

    fn clean(
        &self,
        caselist_state: &CaselistState,
        tests: &[&TestCase],
        results: &[RunnerResult],
    ) -> Result<()> {
        let test = self.current_test(tests);
        let test_output_dir = self.skqp_output_dir_path(test, caselist_state)?;

        if !results.is_empty()
            && results
                .iter()
                .all(|x| !x.status.should_save_logs(self.config.save_xfail_logs))
        {
            if let Err(e) = std::fs::remove_dir_all(&test_output_dir)
                .with_context(|| format!("removing caselist at {:?}", &test_output_dir))
            {
                error!("{:?}", e);
            }
        }

        debug!("End test {}", test);
        Ok(())
    }

    fn parse_results(
        &self,
        _caselist_state: &CaselistState,
        tests: &[&TestCase],
        stdout: TimeoutChildStdout,
        timer: Option<Timer>,
    ) -> Result<CaselistResult> {
        let test = self.current_test(tests);
        let parser = SkqpResultParser::new(test);
        parser.parse_with_timer(stdout, timer)
    }

    fn log_path(&self, _caselist_state: &CaselistState, tests: &[&TestCase]) -> Result<PathBuf> {
        let test = self.current_test(tests);
        Ok(self
            .config
            .output_dir
            .join(format!("skqp.{}.log", str::replace(test, "/", "_")).as_str()))
    }

    fn see_more(&self, test_name: &str, caselist_state: &CaselistState) -> String {
        let log_path = self
            .config
            .output_dir
            .join(format!("skqp.{}.log", str::replace(test_name, "/", "_")).as_str());

        let test_output_dir = self
            .skqp_output_dir_path(test_name, caselist_state)
            .unwrap();

        format!(
            "See {:?} and {:?}",
            log_path,
            test_output_dir.to_str().unwrap()
        )
    }

    fn config(&self) -> &TestConfiguration {
        &self.config
    }
}
