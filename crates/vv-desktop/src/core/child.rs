//! 子进程管理：启动、写标准输入、温和停止 / 强制结束、等待退出。
//!
//! 每个子进程由一个后台任务看管；[`Spawned`] 被丢弃时子进程会被强制结束，避免遗留。
//! 平台差异（Windows 上不弹黑窗口、macOS 上经 `open` 启动 Sunshine）在 [`crate::platform`] 里。

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, watch};

/// 要启动的程序。
#[derive(Debug, Clone, Default)]
pub struct ProcessSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    /// 是否给子进程一个可写入的标准输入。
    pub stdin: bool,
    /// 标准输出与标准错误追加写入这个文件；`None` 表示丢弃。
    pub output: Option<PathBuf>,
}

impl ProcessSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            ..Default::default()
        }
    }

    pub fn arg(mut self, a: impl Into<OsString>) -> Self {
        self.args.push(a.into());
        self
    }

    pub fn args<I, S>(mut self, it: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(it.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, d: impl Into<PathBuf>) -> Self {
        self.cwd = Some(d.into());
        self
    }

    pub fn cwd_opt(mut self, d: Option<&Path>) -> Self {
        self.cwd = d.map(Path::to_path_buf);
        self
    }

    pub fn stdin(mut self, on: bool) -> Self {
        self.stdin = on;
        self
    }

    pub fn output(mut self, f: impl Into<PathBuf>) -> Self {
        self.output = Some(f.into());
        self
    }

    /// 便于写日志的一行命令文本。Moonlight 配对的 PIN（`--pin 1234`）和 Sunshine 管理密码
    /// （`--creds 用户名 密码`）会被遮盖，免得写进日志。
    pub fn display(&self) -> String {
        let mut s = self.program.display().to_string();
        let mut hide_next = 0usize;
        let mut prev: Option<&OsString> = None;
        for a in &self.args {
            s.push(' ');
            if hide_next > 0 {
                hide_next -= 1;
                if hide_next == 0 {
                    s.push_str("***");
                    prev = Some(a);
                    continue;
                }
            }
            match prev.map(|p| p.to_string_lossy()) {
                Some(p) if p == "--pin" => s.push_str("****"),
                _ => s.push_str(&a.to_string_lossy()),
            }
            if a == "--creds" {
                // 后面依次是用户名、密码：只遮盖密码。
                hide_next = 2;
            }
            prev = Some(a);
        }
        s
    }
}

/// 子进程的退出情况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    /// 退出码（被信号结束时为 `None`）。
    pub code: Option<i32>,
    /// 中文描述，例如“退出码 1”。
    pub text: String,
}

impl ExitInfo {
    pub fn from_status(st: &std::process::ExitStatus) -> Self {
        if let Some(c) = st.code() {
            return Self {
                code: Some(c),
                text: format!("退出码 {c}"),
            };
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = st.signal() {
                return Self {
                    code: None,
                    text: format!("被信号 {sig} 结束"),
                };
            }
        }
        Self {
            code: None,
            text: "已结束".into(),
        }
    }

    pub fn other(text: impl Into<String>) -> Self {
        Self {
            code: None,
            text: text.into(),
        }
    }
}

/// 发给看管任务的指令。
#[derive(Debug)]
pub enum ChildCtl {
    /// 温和停止（Unix 上发 SIGTERM；Windows 上与强制结束相同）。
    Terminate,
    /// 强制结束。
    Kill,
    /// 往标准输入写一段文字。
    Write(String, oneshot::Sender<io::Result<()>>),
}

/// 一个正在被看管的子进程。
#[derive(Debug)]
pub struct Spawned {
    pid: Option<u32>,
    exit: watch::Receiver<Option<ExitInfo>>,
    ctl: mpsc::UnboundedSender<ChildCtl>,
}

impl Spawned {
    /// 由平台代码构造（自己实现看管任务时用）。
    pub fn from_parts(
        pid: Option<u32>,
        exit: watch::Receiver<Option<ExitInfo>>,
        ctl: mpsc::UnboundedSender<ChildCtl>,
    ) -> Self {
        Self { pid, exit, ctl }
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// 已经退出时返回退出情况。
    pub fn exited(&self) -> Option<ExitInfo> {
        self.exit.borrow().clone()
    }

    /// 等待退出。
    pub async fn wait(&mut self) -> ExitInfo {
        loop {
            if let Some(e) = self.exit.borrow().clone() {
                return e;
            }
            if self.exit.changed().await.is_err() {
                return self
                    .exit
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| ExitInfo::other("看管任务已结束"));
            }
        }
    }

    /// 往标准输入写一行（自动加换行）。
    pub async fn write_line(&self, line: &str) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.ctl
            .send(ChildCtl::Write(format!("{line}\n"), tx))
            .map_err(|_| io::Error::other("进程已结束"))?;
        rx.await.map_err(|_| io::Error::other("进程已结束"))?
    }

    pub fn terminate(&self) {
        let _ = self.ctl.send(ChildCtl::Terminate);
    }

    pub fn kill(&self) {
        let _ = self.ctl.send(ChildCtl::Kill);
    }

    /// 立即强制结束并等它退出（最多 5 秒）。用于不需要正常收尾的进程。
    pub async fn kill_and_wait(&mut self) -> ExitInfo {
        if let Some(e) = self.exited() {
            return e;
        }
        self.kill();
        tokio::time::timeout(Duration::from_secs(5), self.wait())
            .await
            .unwrap_or_else(|_| ExitInfo::other("无法结束进程"))
    }

    /// 先温和停止，`grace` 内没退出就强制结束。
    pub async fn stop(&mut self, grace: Duration) -> ExitInfo {
        if let Some(e) = self.exited() {
            return e;
        }
        self.terminate();
        if let Ok(e) = tokio::time::timeout(grace, self.wait()).await {
            return e;
        }
        self.kill();
        tokio::time::timeout(Duration::from_secs(5), self.wait())
            .await
            .unwrap_or_else(|_| ExitInfo::other("无法结束进程"))
    }
}

/// 本进程启动过的子进程（名称, 进程号），自检用来确认退出时没有遗留。
static SPAWNED: std::sync::Mutex<Vec<(String, u32)>> = std::sync::Mutex::new(Vec::new());

/// 记下一个启动过的子进程。
pub fn register_pid(name: &str, pid: Option<u32>) {
    if let Some(p) = pid {
        SPAWNED.lock().expect("锁中毒").push((name.to_string(), p));
    }
}

/// 本进程启动过的全部子进程（含已经退出的）。
pub fn spawned_pids() -> Vec<(String, u32)> {
    SPAWNED.lock().expect("锁中毒").clone()
}

/// 构造一个 tokio 的 Command（已应用平台设置：Windows 上不弹窗口）。
pub fn command(spec: &ProcessSpec) -> io::Result<tokio::process::Command> {
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&spec.args);
    if let Some(d) = &spec.cwd {
        cmd.current_dir(d);
    }
    cmd.stdin(if spec.stdin {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    match &spec.output {
        Some(path) => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            cmd.stdout(Stdio::from(f.try_clone()?));
            cmd.stderr(Stdio::from(f));
        }
        None => {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }
    }
    cmd.kill_on_drop(true);
    crate::platform::configure_command(&mut cmd);
    Ok(cmd)
}

/// 直接启动一个子进程并看管它。
pub fn spawn(spec: &ProcessSpec) -> io::Result<Spawned> {
    let mut child = command(spec)?.spawn()?;
    tracing::info!("启动子进程（pid {:?}）：{}", child.id(), spec.display());
    let pid = child.id();
    register_pid(
        &spec
            .program
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().to_string()),
        pid,
    );
    let mut stdin = child.stdin.take();
    let (exit_tx, exit_rx) = watch::channel(None);
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ChildCtl>();
    let name = spec
        .program
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().to_string());
    tokio::spawn(async move {
        let mut ctl_open = true;
        loop {
            tokio::select! {
                st = child.wait() => {
                    let info = match st {
                        Ok(st) => ExitInfo::from_status(&st),
                        Err(e) => ExitInfo::other(format!("等待进程失败：{e}")),
                    };
                    tracing::info!("子进程 {name}（pid {pid:?}）已退出：{}", info.text);
                    let _ = exit_tx.send(Some(info));
                    break;
                }
                c = ctl_rx.recv(), if ctl_open => match c {
                    None => {
                        // 管理者不要它了：强制结束。
                        ctl_open = false;
                        let _ = child.start_kill();
                    }
                    Some(ChildCtl::Kill) => {
                        let _ = child.start_kill();
                    }
                    Some(ChildCtl::Terminate) => {
                        if !terminate_pid(pid) {
                            let _ = child.start_kill();
                        }
                    }
                    Some(ChildCtl::Write(text, tx)) => {
                        let r = match stdin.as_mut() {
                            Some(s) => match s.write_all(text.as_bytes()).await {
                                Ok(()) => s.flush().await,
                                Err(e) => Err(e),
                            },
                            None => Err(io::Error::other("子进程没有可写的标准输入")),
                        };
                        let _ = tx.send(r);
                    }
                },
            }
        }
    });
    Ok(Spawned::from_parts(pid, exit_rx, ctl_tx))
}

/// 给进程发温和的停止信号。成功发出返回 `true`；Windows 上总是返回 `false`（调用方改为强制结束）。
pub fn terminate_pid(pid: Option<u32>) -> bool {
    #[cfg(unix)]
    {
        if let Some(p) = pid {
            // SAFETY: 只是向一个进程号发信号。
            return unsafe { libc::kill(p as i32, libc::SIGTERM) } == 0;
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// 运行一个命令直到结束，收集标准输出和标准错误（合在一起）。超时则强制结束并返回 `TimedOut`。
pub async fn run_capture(
    spec: &ProcessSpec,
    timeout: Duration,
) -> io::Result<(Option<i32>, String)> {
    let mut s = spec.clone();
    s.output = None;
    let mut cmd = command(&s)?;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    tracing::debug!("运行：{}", spec.display());
    let child = cmd.spawn()?;
    register_pid(
        &spec
            .program
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().to_string()),
        child.id(),
    );
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            Ok((out.status.code(), text))
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{} 秒内没有结束", timeout.as_secs()),
        )),
    }
}

/// 子进程的哪一路输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutStream {
    Stdout,
    Stderr,
}

/// [`run_until_answer`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer<T> {
    /// 从输出里得出了结论，随即强制结束了进程。`killed`：进程确实是被我们结束的（而不是抢在前面自己退出了）。
    Decided { value: T, killed: bool },
    /// 没从输出里得出结论，进程自己退出了：退出码（被信号结束时为 `None`）和全部输出。
    Exited(Option<i32>, String),
}

/// 运行一个“查询一下就退出”的命令（例如 `Moonlight list`）：逐行看它的输出，`decide` 一旦从某一行
/// 得出结论，就立即强制结束它（Unix 上是 SIGKILL）并返回结论；否则等它自己退出。超时则强制结束并返回 `TimedOut`。
///
/// 为什么不等它自己退出：官方 Moonlight 6.2.0 的命令行模式在退出时有一个竞争——主线程已经在跑
/// 全局对象的析构（`exit()`），网络线程却还在处理 HTTPS 连接（加载 TLS 后端插件时访问已析构的对象），
/// 于是偶尔因 SIGBUS 崩溃，macOS 弹出“Moonlight 意外退出”。它在打印结果之后到真正退出之间
/// 还有约 10 毫秒，在这之前把它强制结束，就不会走到那段代码（强制结束不产生崩溃报告）。
///
/// macOS 上标准输出接一个伪终端：C 运行库对伪终端按行缓冲，结果一打印我们就能读到；
/// 接管道时要到进程退出才写出来，就来不及了。其它系统上仍用管道（只能靠标准错误里的结论或退出码）。
pub async fn run_until_answer<T>(
    spec: &ProcessSpec,
    timeout: Duration,
    decide: impl Fn(OutStream, &str) -> Option<T>,
) -> io::Result<Answer<T>> {
    use tokio::io::AsyncBufReadExt;

    let mut s = spec.clone();
    s.output = None;
    let mut cmd = command(&s)?;
    cmd.stderr(Stdio::piped());
    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<(OutStream, String)>();
    #[cfg(target_os = "macos")]
    let pty_master = match open_pty() {
        Ok((master, slave)) => {
            cmd.stdout(Stdio::from(slave));
            Some(master)
        }
        Err(e) => {
            tracing::debug!("无法打开伪终端（{e}），改用管道");
            cmd.stdout(Stdio::piped());
            None
        }
    };
    #[cfg(not(target_os = "macos"))]
    cmd.stdout(Stdio::piped());
    tracing::debug!("运行：{}", spec.display());
    let mut child = cmd.spawn()?;
    // 放掉父进程这边的伪终端从端副本：子进程退出后读主端才会结束。
    drop(cmd);
    let pid = child.id();
    register_pid(
        &spec
            .program
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().to_string()),
        pid,
    );
    #[cfg(target_os = "macos")]
    if let Some(master) = pty_master {
        let tx = line_tx.clone();
        // 阻塞读：子进程（及所有持有从端的进程）退出后 read 返回错误或 0，线程随之结束。
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut r = std::io::BufReader::new(std::fs::File::from(master));
            let mut line = Vec::new();
            loop {
                line.clear();
                match r.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let l = String::from_utf8_lossy(&line).into_owned();
                        if tx.send((OutStream::Stdout, l)).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    if let Some(out) = child.stdout.take() {
        let tx = line_tx.clone();
        tokio::spawn(async move {
            let mut parts = tokio::io::BufReader::new(out).split(b'\n');
            while let Ok(Some(l)) = parts.next_segment().await {
                let l = String::from_utf8_lossy(&l).into_owned();
                if tx.send((OutStream::Stdout, l)).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(err) = child.stderr.take() {
        let tx = line_tx.clone();
        tokio::spawn(async move {
            let mut parts = tokio::io::BufReader::new(err).split(b'\n');
            while let Ok(Some(l)) = parts.next_segment().await {
                let l = String::from_utf8_lossy(&l).into_owned();
                if tx.send((OutStream::Stderr, l)).is_err() {
                    break;
                }
            }
        });
    }
    drop(line_tx);

    let mut text = String::new();
    let take = |text: &mut String, (which, l): (OutStream, String)| {
        let l = l.trim_end_matches(['\r', '\n']).to_string();
        text.push_str(&l);
        text.push('\n');
        decide(which, &l)
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let mut lines_open = true;
    let status = loop {
        tokio::select! {
            l = line_rx.recv(), if lines_open => match l {
                Some(l) => {
                    if let Some(value) = take(&mut text, l) {
                        let _ = child.start_kill();
                        let st = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                        // 被信号结束时没有退出码；有退出码说明它抢在前面自己退出了。
                        let killed = !matches!(st, Ok(Ok(s)) if s.code().is_some());
                        tracing::debug!(
                            "已从输出得出结论，{}（pid {pid:?}）",
                            if killed { "立即结束了它" } else { "它已自己退出" }
                        );
                        return Ok(Answer::Decided { value, killed });
                    }
                }
                None => lines_open = false,
            },
            st = child.wait() => break st?,
            _ = tokio::time::sleep_until(deadline) => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{} 秒内没有结束", timeout.as_secs()),
                ));
            }
        }
    };
    // 进程已退出：收下还没读到的输出（最多等一小会儿，免得有别的进程意外持有输出管道）。
    let drain_until = tokio::time::Instant::now() + Duration::from_millis(300);
    while lines_open {
        match tokio::time::timeout_at(drain_until, line_rx.recv()).await {
            Ok(Some(l)) => {
                if let Some(value) = take(&mut text, l) {
                    return Ok(Answer::Decided {
                        value,
                        killed: false,
                    });
                }
            }
            Ok(None) | Err(_) => lines_open = false,
        }
    }
    Ok(Answer::Exited(status.code(), text))
}

/// 打开一对伪终端（主端, 从端），都设成 exec 时关闭，免得同时启动的其它子进程继承到它们。
#[cfg(target_os = "macos")]
fn open_pty() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    // SAFETY: 两个输出参数指向有效的整数；其余参数可以为空。
    let r = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openpty 成功后两个文件描述符都归我们所有。
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        use std::os::fd::AsRawFd;
        // SAFETY: 对自己持有的文件描述符设置 FD_CLOEXEC。
        unsafe {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    Ok((master, slave))
}

/// 启动 Sunshine 的方式（平台相关；测试时直接启动假程序）。
pub type SpawnFn = Arc<dyn Fn(&ProcessSpec) -> io::Result<Spawned> + Send + Sync>;

/// 直接启动的 [`SpawnFn`]。
pub fn direct_spawner() -> SpawnFn {
    Arc::new(spawn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_hides_pin_and_password() {
        let s = ProcessSpec::new("/x/Moonlight").args(["pair", "127.0.0.2", "--pin", "0427"]);
        assert_eq!(s.display(), "/x/Moonlight pair 127.0.0.2 --pin ****");
        let s =
            ProcessSpec::new("/x/sunshine").args(["/d/s.conf", "--creds", "vvremote", "Pw9xYz"]);
        assert_eq!(s.display(), "/x/sunshine /d/s.conf --creds vvremote ***");
        let s = ProcessSpec::new("/x/Moonlight").args(["stream", "127.0.0.2", "Desktop"]);
        assert_eq!(s.display(), "/x/Moonlight stream 127.0.0.2 Desktop");
    }

    #[cfg(unix)]
    fn sh(script: &str) -> ProcessSpec {
        ProcessSpec::new("/bin/sh").args(["-c", script])
    }

    #[cfg(unix)]
    fn verdict(which: OutStream, l: &str) -> Option<&'static str> {
        match (which, l) {
            (OutStream::Stdout, "Desktop") => Some("out"),
            (OutStream::Stderr, "not paired") => Some("err"),
            _ => None,
        }
    }

    /// 一得出结论就结束进程，不等它自己退出。
    #[cfg(unix)]
    #[tokio::test]
    async fn answer_kills_right_after_the_verdict() {
        let dir = std::env::temp_dir().join(format!("vv-answer-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("still-running");
        let t0 = std::time::Instant::now();
        let r = run_until_answer(
            &sh(&format!(
                "echo 'Redirecting log output to x' >&2; echo Desktop; sleep 3; touch '{}'",
                marker.display()
            )),
            Duration::from_secs(10),
            verdict,
        )
        .await
        .unwrap();
        assert_eq!(
            r,
            Answer::Decided {
                value: "out",
                killed: true
            }
        );
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        tokio::time::sleep(Duration::from_millis(3500)).await;
        assert!(!marker.exists(), "进程应已被结束");

        // 标准错误里的结论同样立即生效。
        let r = run_until_answer(
            &sh("echo 'not paired' >&2; sleep 3"),
            Duration::from_secs(10),
            verdict,
        )
        .await
        .unwrap();
        assert_eq!(
            r,
            Answer::Decided {
                value: "err",
                killed: true
            }
        );

        // 没有结论：等它自己退出，带回退出码和输出。
        let r = run_until_answer(
            &sh("echo hello; echo oops >&2; exit 3"),
            Duration::from_secs(10),
            verdict,
        )
        .await
        .unwrap();
        match r {
            Answer::Exited(Some(3), text) => {
                assert!(text.contains("hello") && text.contains("oops"), "{text}");
            }
            other => panic!("{other:?}"),
        }

        // 超时：强制结束并报错。
        let t0 = std::time::Instant::now();
        let e = run_until_answer(&sh("sleep 5"), Duration::from_millis(300), verdict)
            .await
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
