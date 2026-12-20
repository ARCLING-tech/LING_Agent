//! ling clean（回到出厂状态）和 ling delete（连程序一起彻底删除）。
//! 先列清单、要用户打 yes 确认；停服务和停后台由 main.rs 做，这里只算要删什么和真正删除。
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

/// 安装脚本往 shell 配置文件里加的那一行带这个标记，delete 时按它删掉
pub const RC_MARK: &str = "# 由 LING 安装添加";
const RC_FILES: [&str; 4] = [".zshrc", ".bashrc", ".bash_profile", ".profile"];

pub struct Plan {
    /// 个人数据：数据目录、统一文件夹
    pub data: Vec<PathBuf>,
    /// FreeFall 留在 ~/.freefall 里的控制口和锁（只删 LING 用过的这几样）
    pub freefall_runtime: Vec<PathBuf>,
    /// 临时文件
    pub temp: Vec<PathBuf>,
    /// 只有 delete 才有
    pub program: Option<Program>,
}

pub struct Program {
    /// 安装文件夹（程序、models、python）；认不出是安装版就是 None，只提示不删
    pub dir: Option<PathBuf>,
    /// ~/.local/bin/ling 这种指向本程序的链接
    pub link: Option<PathBuf>,
    /// shell 配置文件里带 RC_MARK 的行
    pub rc_files: Vec<PathBuf>,
    /// ~/.local/share/ling-* 另装的工具（网页工具等）
    pub tools: Vec<PathBuf>,
}

/// 安装文件夹的认法：程序旁边有 models 文件夹（发布包就是这样），且不是用户目录或根目录
/// 通过 ~/.local/bin/ling 这种链接运行时 exe 是链接本身，先解析到真实位置
pub fn install_dir(exe: &Path, user: &Path) -> Option<PathBuf> {
    let exe = real(exe);
    let user = real(user);
    let dir = exe.parent()?;
    if dir == user.as_path() || dir.parent().is_none() || !dir.join("models").is_dir() { return None; }
    Some(dir.to_path_buf())
}

pub fn plan(home: &Path, files: &Path, user: &Path, exe: &Path, tool_home: &Path, delete: bool) -> Plan {
    let mut data = vec![home.to_path_buf()];
    if !files.starts_with(home) { data.push(files.to_path_buf()); }
    data.retain(|p| p.exists());
    let freefall_runtime = std::fs::read_dir(tool_home.join(".freefall")).into_iter().flatten().flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == "acting.lock" || n.starts_with("control-")))
        .collect();
    let temp = [std::env::temp_dir().join("ling-capsule.json")].into_iter().filter(|p| p.exists()).collect();
    let program = delete.then(|| {
        let dir = install_dir(exe, user);
        let exe_real = real(exe);
        let link = Some(user.join(".local/bin/ling")).filter(|l| {
            l.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
                && std::fs::canonicalize(l).is_ok() && { let t = real(l); t == exe_real || dir.as_ref().is_some_and(|d| t.starts_with(d)) }
        });
        let rc_files = RC_FILES.iter().map(|f| user.join(f)).filter(|f| std::fs::read_to_string(f).is_ok_and(|s| s.contains(RC_MARK))).collect();
        let tools = std::fs::read_dir(tool_home.join(".local/share")).into_iter().flatten().flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("ling-")))
            .filter(|p| dir.as_ref() != Some(&real(p)))
            .collect();
        Program { dir, link, rc_files, tools }
    });
    Plan { data, freefall_runtime, temp, program }
}

/// 给用户看的清单
pub fn describe(plan: &Plan, files: &Path) -> String {
    let mut out = String::new();
    let line = |out: &mut String, text: String| { out.push_str("  · "); out.push_str(&text); out.push('\n'); };
    out.push_str("会永久删除这些，删了找不回来：\n");
    for p in &plan.data {
        if p == files {
            line(&mut out, format!("{}　收到、下载、生成的所有文件，包括 LongTerm 里长期保留的", p.display()));
        } else {
            line(&mut out, format!("{}　设置和密钥、聊天记录、记忆、子任务、日志、密码库、登录信息", p.display()));
        }
    }
    if !plan.freefall_runtime.is_empty() { line(&mut out, "Computer Live 留下的运行文件".into()); }
    if let Some(program) = &plan.program {
        match &program.dir {
            Some(dir) => line(&mut out, format!("{}　LING 程序、听写模型、Python", dir.display())),
            None => line(&mut out, "（找不到安装文件夹，程序本身不删，只删数据）".into()),
        }
        if let Some(link) = &program.link { line(&mut out, format!("{}　ling 命令", link.display())); }
        for f in &program.rc_files { line(&mut out, format!("{} 里 LING 安装时加的那一行", f.display())); }
        #[cfg(windows)]
        if program.dir.is_some() { line(&mut out, "用户 PATH 里的 LING 安装文件夹".into()); }
        for t in &program.tools { line(&mut out, format!("{}　另装的工具", t.display())); }
        line(&mut out, "开机自启的 LING 服务（如果装过）".into());
    } else {
        line(&mut out, "开机自启的 LING 服务（如果装过）".into());
        out.push_str("程序和听写模型留着。下次打 ling 会从引导页重新开始。\n");
    }
    if plan.data.is_empty() && plan.program.as_ref().is_none_or(|p| p.dir.is_none()) {
        out.push_str("（没找到 LING 的数据，本来就是干净的）\n");
    }
    out
}

/// 解开链接拿真实路径。Windows 上 canonicalize 会带 \\?\ 前缀，PATH 里和 PowerShell 都不认，去掉
fn real(path: &Path) -> PathBuf {
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    if let Some(rest) = p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) && !rest.starts_with("UNC\\") { return PathBuf::from(rest); }
    p
}

fn remove(path: &Path) -> Result<()> {
    let meta = match path.symlink_metadata() { Ok(m) => m, Err(_) => return Ok(()) };
    if meta.is_dir() { std::fs::remove_dir_all(path)?; } else { std::fs::remove_file(path)?; }
    Ok(())
}

/// 删个人数据（clean 和 delete 都做）
pub fn wipe_data(plan: &Plan, tool_home: &Path) -> Result<()> {
    let mut failed = Vec::new();
    for p in plan.data.iter().chain(&plan.freefall_runtime).chain(&plan.temp) {
        if let Err(e) = remove(p) { failed.push(format!("{}：{e}", p.display())); }
    }
    // ~/.freefall 删空了就把文件夹也删掉；里面还有别的（用户自己的 FreeFall）就留着
    let _ = std::fs::remove_dir(tool_home.join(".freefall"));
    if !failed.is_empty() { bail!("有些没删掉：\n{}", failed.join("\n")); }
    Ok(())
}

/// 删程序（只有 delete）。Windows 上正在运行的 ling.exe 删不了自己，安装文件夹交给退出后的 PowerShell 接着删。
pub fn wipe_program(program: &Program) -> Result<()> {
    let mut failed = Vec::new();
    for p in program.link.iter().chain(&program.tools) {
        if let Err(e) = remove(p) { failed.push(format!("{}：{e}", p.display())); }
    }
    for f in &program.rc_files {
        if let Ok(text) = std::fs::read_to_string(f) {
            let kept: String = text.split_inclusive('\n').filter(|l| !l.contains(RC_MARK)).collect();
            if let Err(e) = std::fs::write(f, kept) { failed.push(format!("{}：{e}", f.display())); }
        }
    }
    if let Some(dir) = &program.dir {
        #[cfg(not(windows))]
        if let Err(e) = remove(dir) { failed.push(format!("{}：{e}", dir.display())); }
        #[cfg(windows)]
        if let Err(e) = windows_remove_later(dir) { failed.push(format!("{}：{e}", dir.display())); }
    }
    if !failed.is_empty() { bail!("有些没删掉：\n{}", failed.join("\n")); }
    Ok(())
}

#[cfg(windows)]
fn windows_remove_later(dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    // 路径走环境变量，免得引号和中文路径出问题
    let path_fix = "$d=$env:LING_DIR.TrimEnd('\\'); $p=[Environment]::GetEnvironmentVariable('Path','User'); if($p){ $n=($p -split ';' | Where-Object { $_ -and ($_.TrimEnd('\\') -ne $d) }) -join ';'; [Environment]::SetEnvironmentVariable('Path',$n,'User') }";
    let status = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", path_fix])
        .env("LING_DIR", dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW).status()?;
    if !status.success() { bail!("用户 PATH 没改成功，请在「编辑账户的环境变量」里手动删掉这一项"); }
    let later = "for($i=0; $i -lt 30 -and (Test-Path -LiteralPath $env:LING_DIR); $i++){ Start-Sleep -Seconds 1; Remove-Item -LiteralPath $env:LING_DIR -Recurse -Force -ErrorAction SilentlyContinue }";
    Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", later])
        .env("LING_DIR", dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plan_finds_data_program_and_tools() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path();
        let home = user.join(".ling"); std::fs::create_dir_all(home.join("chat")).unwrap();
        let files = user.join("LingFiles"); std::fs::create_dir_all(files.join("LongTerm")).unwrap();
        let inst = user.join(".local/share/ling"); std::fs::create_dir_all(inst.join("models")).unwrap();
        let exe = inst.join("ling"); std::fs::write(&exe, b"x").unwrap();
        std::fs::create_dir_all(user.join(".local/share/ling-browser")).unwrap();
        std::fs::create_dir_all(user.join(".local/share/other")).unwrap();
        std::fs::create_dir_all(user.join(".freefall")).unwrap();
        std::fs::write(user.join(".freefall/control-1.sock"), b"").unwrap();
        std::fs::write(user.join(".freefall/mine.json"), b"").unwrap();
        std::fs::write(user.join(".zshrc"), format!("alias a=b\nexport PATH=\"$HOME/.local/bin:$PATH\" {RC_MARK}\n")).unwrap();
        #[cfg(unix)] {
            std::fs::create_dir_all(user.join(".local/bin")).unwrap();
            std::os::unix::fs::symlink(&exe, user.join(".local/bin/ling")).unwrap();
        }

        let clean = plan(&home, &files, user, &exe, user, false);
        assert_eq!(clean.data, vec![home.clone(), files.clone()]);
        assert!(clean.program.is_none());
        assert!(describe(&clean, &files).contains("LongTerm"));

        let del = plan(&home, &files, user, &exe, user, true);
        let program = del.program.as_ref().unwrap();
        assert_eq!(program.dir, std::fs::canonicalize(&inst).ok());
        #[cfg(unix)] assert_eq!(install_dir(&user.join(".local/bin/ling"), user), std::fs::canonicalize(&inst).ok());
        assert_eq!(program.tools, vec![user.join(".local/share/ling-browser")]);
        #[cfg(unix)] assert_eq!(program.link.as_deref(), Some(user.join(".local/bin/ling").as_path()));

        wipe_data(&del, user).unwrap();
        wipe_program(program).unwrap();
        assert!(!home.exists() && !files.exists() && !inst.exists());
        assert!(!user.join(".local/share/ling-browser").exists() && user.join(".local/share/other").exists());
        assert!(user.join(".freefall/mine.json").exists() && !user.join(".freefall/control-1.sock").exists());
        assert_eq!(std::fs::read_to_string(user.join(".zshrc")).unwrap(), "alias a=b\n");
        #[cfg(unix)] assert!(user.join(".local/bin/ling").symlink_metadata().is_err());
    }

    #[test]
    fn dev_build_is_not_an_install() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("target/release/ling");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert!(install_dir(&exe, root.path()).is_none());
    }
}
