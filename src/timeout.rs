use mio::{Events, Interest, Poll, Token};
use std::io::{Error, ErrorKind, Read, Result};
use std::ops::{Deref, DerefMut};
use std::process::Child;
use std::time::Duration;

pub struct TimeoutChild {
    inner: Child,
    poll: Poll,
    stdout: Option<imp::Stdio>,
    stderr: Option<imp::Stdio>,
    timeout: Duration,
}

impl TimeoutChild {
    const TOKEN_STDOUT: usize = 0;
    const TOKEN_STDERR: usize = 1;

    pub fn stdout(&mut self) -> Option<TimeoutChildStdout> {
        if self.stdout.is_some() {
            Some(TimeoutChildStdout { child: self })
        } else {
            None
        }
    }

    pub fn stderr(&mut self) -> Option<TimeoutChildStderr> {
        if self.stderr.is_some() {
            Some(TimeoutChildStderr { child: self })
        } else {
            None
        }
    }

    fn poll(&mut self) -> Result<()> {
        let mut events = Events::with_capacity(8);
        self.poll.poll(&mut events, Some(self.timeout))?;
        if events.is_empty() {
            return Err(Error::from(ErrorKind::TimedOut));
        }

        for event in &events {
            match event.token().0 {
                Self::TOKEN_STDOUT => {}
                Self::TOKEN_STDERR => {}
                _ => panic!("Unexpected event token"),
            };
        }

        Ok(())
    }
}

pub trait TimeoutChildExt {
    fn with_timeout(self, timeout: Duration) -> TimeoutChild;
}

impl TimeoutChildExt for Child {
    fn with_timeout(mut self, timeout: Duration) -> TimeoutChild {
        let mut stdout = self.stdout.take().map(imp::new);
        let mut stderr = self.stderr.take().map(imp::new);
        let poll = Poll::new().unwrap();

        if let Some(ref mut stdout) = stdout {
            poll.registry()
                .register(
                    stdout,
                    Token(TimeoutChild::TOKEN_STDOUT),
                    Interest::READABLE,
                )
                .unwrap();
        }
        if let Some(ref mut stderr) = stderr {
            poll.registry()
                .register(
                    stderr,
                    Token(TimeoutChild::TOKEN_STDERR),
                    Interest::READABLE,
                )
                .unwrap();
        }

        TimeoutChild {
            inner: self,
            poll,
            stdout,
            stderr,
            timeout,
        }
    }
}

impl Deref for TimeoutChild {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for TimeoutChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

pub struct TimeoutChildStdout<'a> {
    child: &'a mut TimeoutChild,
}

impl<'a> Read for TimeoutChildStdout<'a> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        loop {
            match self.child.stdout.as_ref().unwrap().read(buf) {
                Ok(r) => return Ok(r),
                Err(ref err) if err.kind() == ErrorKind::WouldBlock => self.child.poll()?,
                Err(e) => return Err(e),
            }
        }
    }
}

pub struct TimeoutChildStderr<'a> {
    child: &'a mut TimeoutChild,
}

impl<'a> Read for TimeoutChildStderr<'a> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        loop {
            match self.child.stderr.as_ref().unwrap().read(buf) {
                Ok(r) => return Ok(r),
                Err(ref err) if err.kind() == ErrorKind::WouldBlock => self.child.poll()?,
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use mio::unix::pipe::Receiver;

    pub(super) type Stdio = Receiver;
    pub(super) trait IntoStdio: Into<Receiver> {}
    impl<T> IntoStdio for T where T: Into<Receiver> {}

    pub(super) fn new(inner: impl IntoStdio) -> Stdio {
        let receiver = inner.into();
        receiver.set_nonblocking(true).unwrap();
        receiver
    }
}
