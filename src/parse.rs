use std::time::Duration;

// See s_qpTestResultMap in qpTestLog.c
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TestStatus {
    Pass,
    Fail,
    QualityWarning,
    CompatibilityWarning,
    Pending,
    NotSupported,
    ResourceError,
    InternalError,
    Crash,
    Timeout,
    Waiver,
}

#[derive(Debug)]
pub struct TestResult {
    pub name: String,
    pub status: TestStatus,
    pub duration: Duration,
    pub subtests: Vec<TestResult>,
}

#[derive(Debug)]
pub struct CaselistResult {
    pub results: Vec<TestResult>,
    pub stdout: Vec<String>,
}

// For comparing equality, we ignore the test runtime (particularly of use for the unit tests )
impl PartialEq for TestResult {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.status == other.status && self.subtests == other.subtests
    }
}

// For comparing equality, we ignore the test runtime (particularly of use for the unit tests )
impl PartialEq for CaselistResult {
    fn eq(&self, other: &Self) -> bool {
        self.results == other.results && self.stdout == other.stdout
    }
}
