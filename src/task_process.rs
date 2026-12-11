//! 安装任务拥有独立进程组/Job；取消与错误返回同时回收其后代进程。
use crate::window_util::CreateNoWindow;
#[cfg(unix)]
use command_group::CommandGroup;
use std::{
    io,
    process::{ChildStderr, ChildStdout, Command, ExitStatus},
};

pub(crate) struct TaskChild {
    #[cfg(windows)]
    child: crate::backend_process::BackendChild,
    #[cfg(unix)]
    child: command_group::GroupChild,
    status: Option<ExitStatus>,
}

impl TaskChild {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        command.create_no_window();
        #[cfg(windows)]
        let child = crate::backend_process::BackendChild::spawn(command)?;
        #[cfg(unix)]
        let child = command.group().spawn()?;
        Ok(Self {
            child,
            status: None,
        })
    }
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        #[cfg(windows)]
        {
            self.child.take_stdout()
        }
        #[cfg(unix)]
        {
            self.child.inner().stdout.take()
        }
    }
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        #[cfg(windows)]
        {
            self.child.take_stderr()
        }
        #[cfg(unix)]
        {
            self.child.inner().stderr.take()
        }
    }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        if self.child.try_wait()?.is_some() {
            return self.wait().map(Some);
        }
        Ok(None)
    }
    pub fn kill(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        if self.status.is_some() {
            return Ok(());
        }
        self.child.kill()
    }
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        #[cfg(windows)]
        let status = {
            // 安装命令退出后，其辅助进程不应跨阶段存活。先保存根命令的
            // 退出码，再终止 Job 并确认回收，避免把成功更新误报为超时。
            let status = self.child.wait_root()?;
            self.child.kill()?;
            self.child.wait()?;
            status
        };
        #[cfg(unix)]
        let status = self.child.wait()?;
        self.status = Some(status);
        Ok(status)
    }
}
impl Drop for TaskChild {
    fn drop(&mut self) {
        let _ = self.kill();
        let _ = self.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::Path,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };
    const FIXTURE: &str = "task_process::tests::task_fixture";
    fn fixture(dir: &Path, role: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", FIXTURE, "--nocapture"])
            .env("AZURPILOT_TASK_TEST_DIR", dir)
            .env("AZURPILOT_TASK_TEST_ROLE", role)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        command
    }
    #[test]
    fn task_fixture() {
        let Some(dir) = std::env::var_os("AZURPILOT_TASK_TEST_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let role = std::env::var("AZURPILOT_TASK_TEST_ROLE").unwrap();
        if role == "root" {
            let _worker = fixture(&dir, "worker").create_no_window().spawn().unwrap();
        }
        if role == "finished" || role == "failed" {
            let _worker = fixture(&dir, "worker")
                .stdout(Stdio::inherit())
                .create_no_window()
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !dir.join("worker").is_file() {
                assert!(Instant::now() < deadline, "worker did not start");
                thread::sleep(Duration::from_millis(20));
            }
            std::process::exit(if role == "failed" { 37 } else { 0 });
        }
        fs::write(dir.join(role), std::process::id().to_string()).unwrap();
        thread::sleep(Duration::from_secs(30));
    }
    #[test]
    fn cancelling_an_install_task_reaps_its_worker_and_preserves_environment_files() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join(".venv")).unwrap();
        fs::write(temp.path().join(".venv/keep"), "environment").unwrap();
        let mut child = TaskChild::spawn(&mut fixture(temp.path(), "root")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !temp.path().join("worker").is_file() {
            assert!(Instant::now() < deadline, "fixture did not start");
            thread::sleep(Duration::from_millis(20));
        }
        let pid = fs::read_to_string(temp.path().join("worker"))
            .unwrap()
            .parse::<u32>()
            .unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let system = sysinfo::System::new_all();
        if let Some(process) = system.process(sysinfo::Pid::from_u32(pid)) {
            assert_eq!(process.status(), sysinfo::ProcessStatus::Zombie);
        }
        assert_eq!(
            fs::read_to_string(temp.path().join(".venv/keep")).unwrap(),
            "environment"
        );
    }

    #[cfg(windows)]
    fn check_finished_task(role: &str, expected_code: i32, poll: bool) {
        use std::{io::Read, sync::mpsc};
        use winapi::um::{
            handleapi::CloseHandle, processthreadsapi::OpenProcess, synchapi::WaitForSingleObject,
            winnt::SYNCHRONIZE,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut command = fixture(dir.path(), role);
        command.stdout(Stdio::piped());
        let mut child = TaskChild::spawn(&mut command).unwrap();
        let mut stdout = child.take_stdout().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut output = String::new();
            let _ = tx.send(stdout.read_to_string(&mut output));
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !dir.path().join("worker").is_file() {
            assert!(Instant::now() < deadline, "worker did not start");
            thread::sleep(Duration::from_millis(20));
        }
        let pid = fs::read_to_string(dir.path().join("worker"))
            .unwrap()
            .parse::<u32>()
            .unwrap();
        // 持有句柄后再等待根进程，避免 PID 复用影响退出断言。
        let worker = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        assert!(!worker.is_null());
        let status = if poll {
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "task did not finish");
                thread::sleep(Duration::from_millis(20));
            }
        } else {
            child.wait().unwrap()
        };
        assert_eq!(status.code(), Some(expected_code));
        assert_eq!(
            child.wait().unwrap(),
            status,
            "repeat wait must preserve root status"
        );
        assert_eq!(
            unsafe { WaitForSingleObject(worker, 3000) },
            0,
            "task worker leaked"
        );
        unsafe {
            CloseHandle(worker);
        }
        rx.recv_timeout(Duration::from_secs(2))
            .expect("worker kept stdout open")
            .unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn successful_task_reaps_remaining_worker_and_closes_pipe() {
        check_finished_task("finished", 0, false);
    }

    #[cfg(windows)]
    #[test]
    fn polling_failed_task_reaps_worker_and_preserves_failure() {
        check_finished_task("failed", 37, true);
    }
}
