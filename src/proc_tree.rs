//! 子进程树管理：超时或任务被取消时整棵进程树查杀。
//!
//! 背景（2026-12-25 `find /` 事故）：MSYS 的 bash 读完 stdin 脚本后可能先退出，
//! 把 `find` 留在 `/proc/registry` 里空转成孤儿进程——`taskkill /T` 顺着父进程链
//! 找不到它（父进程已不在），只杀直接子进程罩不住孙子进程。
//!
//! 方案：
//! - Windows：把直接子进程加入专属 Job Object，子孙进程自动继承；查杀时
//!   `TerminateJobObject` 一次带走整棵树（含父进程已退出的孤儿）。Job Object
//!   不设 `KILL_ON_JOB_CLOSE`：正常执行结束（`disarm`）后关闭句柄，让
//!   `nohup ... &` 这类用户有意留下的后台进程保持原有行为。
//! - Unix：子进程 `process_group(0)` 自成进程组，查杀时 `kill(-pgid, SIGKILL)`。
//!
//! 调用约定：`spawn` 前 `configure(&mut cmd)`，`spawn` 后立即 `attach(&child)`；
//! 正常结束时 `disarm()`；超时 / 出错直接 `terminate()`；析构时若未 `disarm`
//! 视作取消（如 `Task::abort` 丢弃 future）自动查杀。

pub struct ProcessTree {
    armed: bool,
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(windows)]
    pid: Option<u32>,
    #[cfg(unix)]
    pgid: Option<i32>,
}

#[cfg(windows)]
// SAFETY：Job Object 句柄由本结构独占持有，只用于 TerminateJobObject / CloseHandle，
// 不跨线程解引用；跨 await 携带（async 块需 Send）是安全的。
unsafe impl Send for ProcessTree {}

impl ProcessTree {
    /// spawn 前的平台配置：Unix 下让子进程自成进程组（pgid = 子进程 pid）。
    pub fn configure(cmd: &mut tokio::process::Command) {
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(not(unix))]
        let _ = cmd;
    }

    /// spawn 后立即绑定子进程树。Windows 上 Job Object 创建或绑定失败时退化为
    /// 仅记录 pid（终止时 `taskkill /T` 兜底；能杀直接子进程及其现存子树）。
    pub fn attach(child: &tokio::process::Child) -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW,
            };

            let pid = child.id();
            let mut job: HANDLE = std::ptr::null_mut();
            let raw_job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if !raw_job.is_null() {
                let attached = match child.raw_handle() {
                    Some(h) => {
                        let ok = unsafe { AssignProcessToJobObject(raw_job, h) };
                        ok != 0
                    }
                    None => false,
                };
                if attached {
                    job = raw_job;
                } else {
                    unsafe { CloseHandle(raw_job) };
                }
            }
            Self {
                armed: true,
                job,
                pid,
            }
        }
        #[cfg(unix)]
        {
            Self {
                armed: true,
                pgid: child.id().map(|p| p as i32),
            }
        }
    }

    /// 正常执行结束：解除武装，析构时不再查杀（保留后台进程的原有行为）。
    pub fn disarm(&mut self) {
        self.armed = false;
        #[cfg(windows)]
        unsafe {
            if !self.job.is_null() {
                windows_sys::Win32::Foundation::CloseHandle(self.job);
                self.job = std::ptr::null_mut();
            }
        }
    }

    /// 立即查杀整棵进程树（幂等）。
    pub fn terminate(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        #[cfg(windows)]
        {
            if !self.job.is_null() {
                unsafe {
                    windows_sys::Win32::System::JobObjects::TerminateJobObject(self.job, 1);
                }
                return;
            }
            if let Some(pid) = self.pid {
                // 兜底：Job Object 不可用时按 pid 杀直接进程树。忽略失败（进程可能已退出）。
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid {
                if pgid > 1 {
                    let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
                }
            }
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.terminate();
        #[cfg(windows)]
        unsafe {
            if !self.job.is_null() {
                windows_sys::Win32::Foundation::CloseHandle(self.job);
                self.job = std::ptr::null_mut();
            }
        }
    }
}
