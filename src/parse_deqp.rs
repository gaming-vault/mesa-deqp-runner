use anyhow::Result;
use regex::Regex;
use std::io::BufRead;
use std::str::FromStr;
#[derive(Debug, PartialEq)]
pub enum DeqpStatus {
    Pass,
    Fail,
    NotSupported,
    CompatibilityWarning,
    QualityWarning,
    Crash,
}

impl FromStr for DeqpStatus {
    type Err = anyhow::Error;

    // Parses the status name from dEQP's output.
    fn from_str(input: &str) -> Result<DeqpStatus, Self::Err> {
        match input {
            "Pass" => Ok(DeqpStatus::Pass),
            "Fail" => Ok(DeqpStatus::Fail),
            "NotSupported" => Ok(DeqpStatus::NotSupported),
            "CompatibilityWarning" => Ok(DeqpStatus::CompatibilityWarning),
            "QualityWarning" => Ok(DeqpStatus::QualityWarning),
            _ => anyhow::bail!("unknown dEQP status '{}'", input),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct DeqpTestResult {
    pub name: String,
    pub status: DeqpStatus,
}

#[allow(dead_code)]
pub fn parse_deqp_results<B>(deqp_output: B) -> Result<Vec<DeqpTestResult>>
where
    B: BufRead,
{
    // TODO: Timeout handling around the BufRead
    let mut test_name: Option<String> = None;
    lazy_static! {
        static ref TEST_RE: Regex = Regex::new("Test case '(.*)'..").unwrap();
        static ref STATUS_RE: Regex = Regex::new("  (.*) \\(.*\\)").unwrap();
    }

    let mut results = Vec::new();

    for line in deqp_output.lines() {
        match line {
            Ok(line) => {
                if let Some(ref name) = test_name {
                    if let Some(cap) = STATUS_RE.captures(&line) {
                        let status = DeqpStatus::from_str(&cap[1])?;

                        results.push(DeqpTestResult {
                            name: name.clone(),
                            status,
                        });
                        test_name = None;
                    }
                } else if let Some(cap) = TEST_RE.captures(&line) {
                    test_name = Some(cap[1].to_string());
                }
            }
            _ => {}
        }
    }
    if let Some(ref name) = test_name {
        results.push(DeqpTestResult {
            name: name.clone(),
            status: DeqpStatus::Crash,
        });
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_deqp_results_status() {
        let output = "
Writing test log into /home/anholt/TestResults.qpa
dEQP Core git-f442587f49bded2eec0c04fca6eb78d60ee83e8f (0xf442587f) starting..
  target implementation = 'Surfaceless'

Test case 'dEQP-GLES2.test.p'..
  Pass (Supported)

Test case 'dEQP-GLES2.test.f'..
  Fail (Found invalid pixel values)

Test case 'dEQP-GLES2.test.ns'..
  NotSupported (GL_EXT_tessellation_shader is not supported)

Test case 'dEQP-GLES2.test.q'..
  QualityWarning (not so hot)

Test case 'dEQP-GLES2.test.c'..
  CompatibilityWarning (some bug)

DONE!

Test run totals:
  Passed:        6/6 (100.0%)
  Failed:        0/6 (0.0%)
  Not supported: 0/6 (0.0%)
  Warnings:      0/6 (0.0%)
  Waived:        0/6 (0.0%)";

        assert_eq!(
            parse_deqp_results(&mut output.as_bytes()).unwrap(),
            vec![
                DeqpTestResult {
                    name: "dEQP-GLES2.test.p".to_string(),
                    status: DeqpStatus::Pass,
                },
                DeqpTestResult {
                    name: "dEQP-GLES2.test.f".to_string(),
                    status: DeqpStatus::Fail,
                },
                DeqpTestResult {
                    name: "dEQP-GLES2.test.ns".to_string(),
                    status: DeqpStatus::NotSupported,
                },
                DeqpTestResult {
                    name: "dEQP-GLES2.test.q".to_string(),
                    status: DeqpStatus::QualityWarning,
                },
                DeqpTestResult {
                    name: "dEQP-GLES2.test.c".to_string(),
                    status: DeqpStatus::CompatibilityWarning,
                },
            ]
        );
    }

    #[test]
    /// Test parsing a run that didn't produce any results, common when doing something like
    /// using a test list for the wrong deqp binary.
    fn test_parse_deqp_results_not_found() {
        let output = "
dEQP Core git-f442587f49bded2eec0c04fca6eb78d60ee83e8f (0xf442587f) starting..
  target implementation = 'Surfaceless'

DONE!

Test run totals:
  Passed:        0/0 (0.0%)
  Failed:        0/0 (0.0%)
  Not supported: 0/0 (0.0%)
  Warnings:      0/0 (0.0%)
  Waived:        0/0 (0.0%)";

        assert_eq!(
            parse_deqp_results(&mut output.as_bytes()).unwrap(),
            Vec::new()
        );
    }
    #[test]
    fn test_parse_deqp_results_crash() {
        let output = "
Writing test log into /home/anholt/TestResults.qpa
dEQP Core git-f442587f49bded2eec0c04fca6eb78d60ee83e8f (0xf442587f) starting..
  target implementation = 'Surfaceless'

Test case 'dEQP-GLES2.test.p'..
  Pass (Supported)

Test case 'dEQP-GLES2.test.c'..";

        assert_eq!(
            parse_deqp_results(&mut output.as_bytes()).unwrap(),
            vec![
                DeqpTestResult {
                    name: "dEQP-GLES2.test.p".to_string(),
                    status: DeqpStatus::Pass,
                },
                DeqpTestResult {
                    name: "dEQP-GLES2.test.c".to_string(),
                    status: DeqpStatus::Crash,
                },
            ]
        );
    }

    #[test]
    fn test_parse_deqp_results_parse_fail() {
        let output = "
Writing test log into /home/anholt/TestResults.qpa
dEQP Core git-f442587f49bded2eec0c04fca6eb78d60ee83e8f (0xf442587f) starting..
  target implementation = 'Surfaceless'

Test case 'dEQP-GLES2.test.p'..
  Pass (Supported)

Test case 'dEQP-GLES2.test.parsefail'..
  UnknownStatus (unknown)";

        assert!(parse_deqp_results(&mut output.as_bytes()).is_err());
    }

    // TODO: Test timeouts
}
