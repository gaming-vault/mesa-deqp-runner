use anyhow::Result;

use crate::parse::{ParserState, ResultParser};
use crate::TestStatus;
use regex::Regex;

enum Vkd3dParseState {
    Init,
    Begun,
    Ended,
}

pub struct Vkd3dResultParser {
    test_name: String,
    state: Vkd3dParseState,
    begin_re: Regex,
    end_re: Regex,
    executed_re: Regex,
}

impl Vkd3dResultParser {
    pub fn new(name: &str) -> Vkd3dResultParser {
        let executed_re = "d3d12: (?<executed>[0-9]+) tests executed \\((?<fails>[0-9]+) failures, (?<success_todo>[0-9]+) successful todo, (?<skipped>[0-9]+) skipped, (?<todo>[0-9]+) todo, (?<bugs>[0-9]+) bugs\\)";
        Vkd3dResultParser {
            test_name: name.into(),
            begin_re: Regex::new(&format!("d3d12: =+ {name} begin =+")).unwrap(),
            end_re: Regex::new(&format!("d3d12: =+ {name} end =+")).unwrap(),
            // Store the regex here to avoid re-creating them for each line of output.
            executed_re: Regex::new(executed_re).unwrap(),
            state: Vkd3dParseState::Init,
        }
    }
}

impl ResultParser for Vkd3dResultParser {
    fn initialize(&mut self) -> Option<ParserState> {
        Some(ParserState::BeginTest(self.test_name.to_owned()))
    }

    fn parse_line(&mut self, line: &str) -> Result<Option<ParserState>> {
        match self.state {
            Vkd3dParseState::Init => {
                if self.begin_re.is_match(line) {
                    self.state = Vkd3dParseState::Begun;
                    return Ok(Some(ParserState::BeginTest(self.test_name.to_owned())));
                };
            }
            Vkd3dParseState::Begun => {
                if self.end_re.is_match(line) {
                    self.state = Vkd3dParseState::Ended;
                };
            }
            Vkd3dParseState::Ended => {
                if let Some(cap) = self.executed_re.captures(line) {
                    let executed: u32 = cap["executed"].parse().unwrap_or(0);
                    if executed == 0 {
                        // Shouldn't happen.
                        return Ok(Some(ParserState::EndTest(TestStatus::Crash)));
                    }

                    let fails: u32 = cap["fails"].parse().unwrap_or(0);
                    //let success_todo: u32 = cap["success_todo"].parse().unwrap_or(0);
                    let skipped: u32 = cap["skipped"].parse().unwrap_or(0);
                    //let todo: u32 = cap["todo"].parse().unwrap_or(0);
                    //let bugs: u32 = cap["bugs"].parse().unwrap_or(0);

                    if fails > 0 {
                        return Ok(Some(ParserState::EndTest(TestStatus::Fail)));
                    }
                    if skipped > 0 {
                        return Ok(Some(ParserState::EndTest(TestStatus::Skip)));
                    }
                    return Ok(Some(ParserState::EndTest(TestStatus::Pass)));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_stdout_to_status(name: &str, stdout: &str) -> Result<TestStatus> {
        let parser = Vkd3dResultParser::new(name);
        let results = parser
            .parse_with_timer(stdout.as_bytes(), None, None)
            .unwrap()
            .results;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, name);

        Ok(results[0].status)
    }

    #[test]
    fn parse_supported_testcase() {
        let stdout = r#"
d3d12:726: Driver name: radv, driver info: Mesa 26.0.0-devel (git-24b4da35e9).
d3d12: ======== test_hull_shader_control_point_phase_dxil begin ========
d3d12: ======== test_hull_shader_control_point_phase_dxil end ==========
d3d12: 19 tests executed (0 failures, 0 successful todo, 0 skipped, 0 todo, 0 bugs).
"#;

        assert_eq!(
            parse_stdout_to_status("test_hull_shader_control_point_phase_dxil", stdout).unwrap(),
            TestStatus::Pass
        );
    }

    #[test]
    fn parse_test_successful_todo() {
        let stdout = r#"
d3d12:726: Driver name: turnip Mesa driver, driver info: Mesa 26.1.0-devel (git-51966f54c7).
d3d12: ======== test_enhanced_barrier_discard_behavior begin ========
test_enhanced_barrier_discard_behavior:1503: Todo succeeded: Unexpected value #ffffffff.
d3d12: ======== test_enhanced_barrier_discard_behavior end ==========
d3d12: 18 tests executed (0 failures, 1 successful todo, 0 skipped, 0 todo, 0 bugs)."#;

        assert_eq!(
            parse_stdout_to_status("test_enhanced_barrier_discard_behavior", stdout).unwrap(),
            TestStatus::Pass
        );
    }
    #[test]
    fn parse_test_bug() {
        // This is a report of vkd3d bugs, not driver bugs, so it's a Pass for us.
        let stdout = r#"
d3d12:726: Driver name: turnip Mesa driver, driver info: Mesa 26.1.0-devel (git-51966f54c7).
d3d12: ======== test_line_rasterization begin ========
test_line_rasterization:2855:Test 1: Bug: Got coverage 0x3c0, expected range is 0x13c8 - 0x3ffc.
test_line_rasterization:2859:Test 1: Bug: Got alpha 0, expected 1.
test_line_rasterization:2855:Test 7: Bug: Got coverage 0x3c0, expected range is 0x13c8 - 0x3ffc.
test_line_rasterization:2859:Test 7: Bug: Got alpha 0, expected 1.
d3d12: ======== test_line_rasterization end ==========
d3d12: 108 tests executed (0 failures, 0 successful todo, 0 skipped, 0 todo, 4 bugs)."#;

        assert_eq!(
            parse_stdout_to_status("test_line_rasterization", stdout).unwrap(),
            TestStatus::Pass
        );
    }
}
