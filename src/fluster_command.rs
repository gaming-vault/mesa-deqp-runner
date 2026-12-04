//! Module for running [fluster](https://github.com/fluendo/fluster) tests.

use crate::parse::ResultParser;
use crate::parse_fluster::FlusterResultParser;
use crate::timeout::{TimeoutChildStdout, Timer};
use crate::{runner_results::*, Caselist, TestGroups};
use crate::{
    CaselistResult, FailCounter, SubRunConfig, TestCase, TestCommand, TestConfiguration,
    TestGroupConfig, TestStatus,
};
use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::BufRead;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub struct FlusterCommand {
    pub run_config: FlusterRunConfig,
    pub config: TestConfiguration,
    pub args: Vec<String>,
    pub results_dir: PathBuf,
}

#[derive(Deserialize, Clone)]
pub struct FlusterRunConfig {
    pub bin: PathBuf,
    pub decoders: Vec<String>,
    pub test_suites_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
pub struct FlusterTomlConfig {
    #[serde(flatten)]
    pub sub_config: SubRunConfig,

    #[serde(flatten)]
    pub fluster_config: FlusterRunConfig,

    #[serde(flatten)]
    pub group_config: TestGroupConfig,
}

impl FlusterTomlConfig {
    pub fn test_groups<'d>(&self, fluster: &'d FlusterCommand) -> Result<TestGroups<'d>> {
        let mut tests = fluster.list_tests().context("Listing fluster tests")?;
        let group_config = self.group_config.with_default_tests_per_group(tests.len());

        fluster.group_tests_per_decoder(&mut tests, &group_config)
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct FlusterVectors {
    pub test_vectors: Vec<FlusterVector>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct FlusterVector {
    pub name: String,
    #[serde(default)]
    pub source_checksum: Option<String>,
}

impl TestStatus {}

impl FlusterCommand {
    fn results_dir(&self, caselist: &Caselist) -> PathBuf {
        self.results_dir.join(format!(
            "fluster-results-{}-{}",
            caselist.run_id, caselist.caselist_id
        ))
    }

    pub fn group_tests_per_decoder<'d>(
        &'d self,
        test_cases: &mut [TestCase],
        group_config: &TestGroupConfig,
    ) -> Result<TestGroups<'d>> {
        let mut test_groups = TestGroups::new();

        for decoder in &self.run_config.decoders {
            let decoder_filter = format!("{decoder}@");
            let tests: Vec<TestCase> = test_cases
                .iter()
                .filter(|x| x.name().starts_with(&decoder_filter))
                .cloned()
                .collect();

            test_groups.append(self.split_tests_to_groups(tests, group_config)?);
        }

        Ok(test_groups)
    }

    pub fn codec_from_decoder(
        decoder: &str,
        codecs: &HashMap<String, Vec<String>>,
    ) -> Option<String> {
        codecs.iter().find_map(|(c, d)| {
            if d.contains(&decoder.to_string()) {
                Some(c.to_string())
            } else {
                None
            }
        })
    }

    pub fn map_codecs_decoders(
        bin: &PathBuf,
        extra_args: &[String],
    ) -> Result<HashMap<String, Vec<String>>> {
        let decoder_re = Regex::new(r" {4}(?P<decoder>.*): .*$")?;
        let codec_re = Regex::new(r"^(?P<codec>[^ ]*)$")?;
        let mut decoders = HashMap::new();
        let mut command = Command::new(bin);
        let output = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .args(extra_args)
            .arg("list")
            .output()
            .context("Running fluster.py list")?;

        let mut found = false;
        let mut current_codec = None;

        for line in output.stdout.lines() {
            let line = line.context("Reading fluster.py list output")?;
            if line == "List of available decoders:" {
                found = true;
                continue;
            }

            if !found {
                continue;
            }

            if let Some(cap) = codec_re.captures(&line) {
                current_codec = Some(cap["codec"].to_string());
            }
            if let Some(cap) = decoder_re.captures(&line) {
                decoders
                    .entry(current_codec.as_ref().context("Parsing decoders")?.clone())
                    .or_insert(vec![])
                    .push(cap["decoder"].to_string());
            }
        }

        Ok(decoders)
    }

    pub fn list_tests(&self) -> Result<Vec<TestCase>> {
        let mut tests = vec![];
        let codecs = Self::map_codecs_decoders(&self.run_config.bin, &self.args)?;
        for decoder in &self.run_config.decoders {
            let mut seen_checksums = HashSet::new();
            let mut seen_names: HashMap<String, (Option<String>, PathBuf)> = HashMap::new();
            let codec = Self::codec_from_decoder(decoder, &codecs)
                .context(format!("Cannot get codec from decoder {}", decoder))?
                .to_lowercase();

            let test_suites = if let Some(path) = &self.run_config.test_suites_dir {
                path.clone().join("test_suites").join(&codec)
            } else {
                self.run_config
                    .bin
                    .parent()
                    .context("Cannot get fluster.py parent dir")?
                    .join("test_suites")
                    .join(&codec)
            };

            let mut suite_files: Vec<_> = test_suites.read_dir()?.collect::<Result<Vec<_>, _>>()?;
            suite_files.sort_by_key(|e| e.path());

            for entry in suite_files {
                let path = entry.path();
                let vectors_file =
                    fs::File::open(&path).context(format!("opening {}", path.to_string_lossy()))?;
                let vectors: FlusterVectors = serde_yaml::from_reader(vectors_file)
                    .context(format!("reading test vector: {}", path.to_string_lossy()))?;

                for v in &vectors.test_vectors {
                    if let Some(ref checksum) = v.source_checksum {
                        if !seen_checksums.insert(checksum.clone()) {
                            continue;
                        }
                    }
                    if let Some((first_checksum, first_path)) = seen_names.get(&v.name) {
                        if first_checksum != &v.source_checksum {
                            anyhow::bail!(
                                "{}: test vector '{}' appears with different source_checksum ({} vs {}), first seen in {}, skipping duplicate. Please report this to fluster maintainers.",
                                path.display(),
                                v.name,
                                first_checksum.as_deref().unwrap_or("none"),
                                v.source_checksum.as_deref().unwrap_or("none"),
                                first_path.display()
                            );
                        }
                        continue;
                    }
                    seen_names.insert(v.name.clone(), (v.source_checksum.clone(), path.clone()));
                    tests.push(TestCase::Named(format!("{}@{}", decoder, v.name)));
                }
            }
        }

        Ok(tests)
    }

    fn split_test_name(test: &str) -> Result<(&str, &str)> {
        test.split_once('@')
            .context(format!("Extracting decoder form test name {test}"))
    }
}

impl TestCommand for FlusterCommand {
    fn name(&self) -> &str {
        "fluster"
    }

    fn config(&self) -> &TestConfiguration {
        &self.config
    }

    fn prepare(&self, caselist: &Caselist) -> Result<Command> {
        let mut command = Command::new(&self.run_config.bin);
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .args(&self.args);

        if let Some(path) = &self.run_config.test_suites_dir {
            command.arg("--test-suites-dir").arg(path);
        }

        let (decoder, _) = Self::split_test_name(caselist.tests[0].name())?;

        command
            .arg("--output")
            .arg(self.results_dir(caselist))
            .arg("run")
            .arg("-j")
            .arg("1")
            .arg("-d")
            .arg(decoder);

        command.arg("--testvectors").args(
            caselist
                .tests
                .iter()
                .map(|t| Self::split_test_name(t.name()).unwrap_or(("", "")).1),
        );

        Ok(command)
    }

    fn parse_results(
        &self,
        _caselist: &Caselist,
        stdout: TimeoutChildStdout,
        timer: Option<Timer>,
        fail_counter: Option<FailCounter>,
    ) -> Result<CaselistResult> {
        let parser = FlusterResultParser::new();
        parser.parse_with_timer(stdout, timer, fail_counter)
    }

    fn clean(&self, caselist: &Caselist, results: &[RunnerResult]) -> Result<()> {
        if !results.is_empty()
            && results
                .iter()
                .all(|x| !x.status.should_save_logs(self.config.save_xfail_logs))
        {
            let log_path = self.results_dir(caselist);
            if log_path.exists() {
                return fs::remove_dir_all(&log_path)
                    .context(format!("Removing logs in {}", log_path.to_string_lossy()));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CaselistResult, TestResult};
    use std::time::Duration;

    fn parse_fluster_results(output: &mut &[u8]) -> Result<CaselistResult> {
        let parser = FlusterResultParser::new();
        parser.parse(output, None)
    }

    fn result(name: &str, status: TestStatus) -> TestResult {
        TestResult {
            name: name.to_string(),
            status,
            duration: Duration::new(0, 0),
            subtests: vec![],
        }
    }

    #[test]
    fn parse_results() -> Result<()> {
        use TestStatus::*;
        let output = "****************************************************************************************************
Running test suite VP8-TEST-VECTORS with decoder GStreamer-VP8-VAAPI-Gst1.0
Using 1 parallel job(s)
****************************************************************************************************

[TEST SUITE      ] (DECODER                   ) TEST VECTOR               ... RESULT
----------------------------------------------------------------------
[VP8-TEST-VECTORS] (GStreamer-VP8-VAAPI-Gst1.0) vp80-00-comprehensive-001 ... Not Run
[VP8-TEST-VECTORS] (GStreamer-VP8-VAAPI-Gst1.0) vp80-00-comprehensive-002 ... Timeout
[VP8-TEST-VECTORS] (GStreamer-VP8-VAAPI-Gst1.0) vp80-00-comprehensive-003 ... Fail
[VP8-TEST-VECTORS] (GStreamer-VP8-VAAPI-Gst1.0) vp80-00-comprehensive-004 ... Success
[VP8-TEST-VECTORS] (GStreamer-VP8-VAAPI-Gst1.0) vp80-00-comprehensive-005 ... Error


Ran 3/3 tests successfully               in 0.166 secs";

        let results = parse_fluster_results(&mut output.as_bytes())?.results;

        assert_eq!(
            results,
            vec!(
                result("GStreamer-VP8-VAAPI-Gst1.0@vp80-00-comprehensive-001", Skip),
                result(
                    "GStreamer-VP8-VAAPI-Gst1.0@vp80-00-comprehensive-002",
                    Timeout,
                ),
                result("GStreamer-VP8-VAAPI-Gst1.0@vp80-00-comprehensive-003", Fail),
                result("GStreamer-VP8-VAAPI-Gst1.0@vp80-00-comprehensive-004", Pass),
                result(
                    "GStreamer-VP8-VAAPI-Gst1.0@vp80-00-comprehensive-005",
                    Crash,
                ),
            )
        );

        Ok(())
    }
}
