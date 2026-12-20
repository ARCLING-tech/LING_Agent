use anyhow::{Context, Result, bail, ensure};
#[allow(unused_imports)]
use std::{path::{Path,PathBuf},process::Command};

fn run(program:&str,args:&[&str])->Result<String> {
    let output=Command::new(program).args(args).output().with_context(||format!("无法运行 {program}"))?;
    ensure!(output.status.success(),"{program} 执行失败：{}",String::from_utf8_lossy(&output.stderr).trim());
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}
#[cfg(any(target_os="macos",target_os="windows",test))]
fn xml(text:&str)->String {text.replace('&',"&amp;").replace('<',"&lt;").replace('>',"&gt;").replace('"',"&quot;").replace('\'',"&apos;")}
#[cfg(any(target_os="macos",target_os="linux"))]
fn user_home()->Result<PathBuf>{dirs::home_dir().context("找不到用户目录")}
pub fn manage(action:&str,home:&Path)->Result<()> {
    ensure!(matches!(action,"install"|"uninstall"|"status"),"用法：ling service install | uninstall | status");
    let exe=std::env::current_exe()?;
    platform(action,home,&exe)
}
/// clean / delete 用：装过开机自启就卸掉，没装什么都不做
pub fn remove_if_installed(home:&Path)->Result<()> {
    #[cfg(target_os="linux")] let path=user_home()?.join(".config").join("systemd").join("user").join(ling_store::names::SYSTEMD);
    #[cfg(target_os="macos")] let path=user_home()?.join("Library").join("LaunchAgents").join(format!("{}.plist",ling_store::names::LAUNCHD));
    #[cfg(target_os="windows")] let path=home.join("service").join("ling-task.xml");
    #[cfg(not(target_os="windows"))] let _=home;
    if path.exists(){platform("uninstall",home,&std::env::current_exe()?)?;}
    Ok(())
}
#[cfg(target_os="linux")]
fn unit_quote(text:&str)->String {format!("\"{}\"",text.replace('\\',"\\\\").replace('"',"\\\"").replace('%',"%%").replace('\n',"\\n").replace('\r',"\\r"))}
#[cfg(target_os="linux")]
fn platform(action:&str,home:&Path,exe:&Path)->Result<()> {
    let path=user_home()?.join(".config").join("systemd").join("user").join(ling_store::names::SYSTEMD);
    match action {
        "install"=>{
            std::fs::create_dir_all(path.parent().unwrap())?;
            let unit=format!("[Unit]\nDescription=LING personal assistant\nAfter=network-online.target\n\n[Service]\nExecStart={} daemon --home {}\nRestart=always\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n",unit_quote(&exe.to_string_lossy()),unit_quote(&home.to_string_lossy()));
            ling_store::private_write(&path,unit.as_bytes())?;
            run("systemctl",&["--user","daemon-reload"])?;run("systemctl",&["--user","enable","--now",ling_store::names::SYSTEMD])?;
            let user=std::env::var("USER").unwrap_or_else(|_|"<用户名>".into());
            println!("已安装并启动 LING 用户服务。\n请执行 loginctl enable-linger {user}，这样不登录也能运行。");
        }
        "uninstall"=>{
            if path.exists(){run("systemctl",&["--user","disable","--now",ling_store::names::SYSTEMD])?;std::fs::remove_file(&path)?;run("systemctl",&["--user","daemon-reload"])?;}
            println!("已卸载 LING 用户服务。");
        }
        "status"=>{if !path.exists(){println!("尚未安装 LING 用户服务。");}else{
            let output=Command::new("systemctl").args(["--user","status",ling_store::names::SYSTEMD,"--no-pager"]).output()?;
            print!("{}",String::from_utf8_lossy(&output.stdout));if !output.stderr.is_empty(){eprint!("{}",String::from_utf8_lossy(&output.stderr));}
        }}
        _=>bail!("无效的服务操作"),
    }Ok(())
}
#[cfg(target_os="macos")]
fn platform(action:&str,home:&Path,exe:&Path)->Result<()> {
    let path=user_home()?.join("Library").join("LaunchAgents").join(format!("{}.plist",ling_store::names::LAUNCHD));
    let name=ling_store::names::LAUNCHD;let domain=format!("gui/{}",unsafe{libc::getuid()});let label=format!("{domain}/{name}");
    match action {
        "install"=>{
            std::fs::create_dir_all(path.parent().unwrap())?;
            let plist=format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>Label</key><string>{name}</string><key>ProgramArguments</key><array><string>{}</string><string>daemon</string><string>--home</string><string>{}</string></array><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>5</integer></dict></plist>\n",xml(&exe.to_string_lossy()),xml(&home.to_string_lossy()));
            if path.exists(){let _=Command::new("launchctl").args(["bootout",&label]).output();}
            ling_store::private_write(&path,plist.as_bytes())?;
            run("launchctl",&["bootstrap",&domain,path.to_str().context("服务路径不是有效文字")?])?;
            println!("已安装 LING 登录启动服务，异常退出后会自动重启。");
        }
        "uninstall"=>{
            if path.exists(){
                if Command::new("launchctl").args(["print",&label]).output()?.status.success(){run("launchctl",&["bootout",&label])?;}
                std::fs::remove_file(&path)?;
            }println!("已卸载 LING 登录启动服务。");
        }
        "status"=>{
            if !path.exists(){println!("尚未安装 LING 登录启动服务。");}else{
                let output=Command::new("launchctl").args(["print",&label]).output()?;
                if output.status.success(){print!("{}",String::from_utf8_lossy(&output.stdout));}else{println!("已安装，但当前未加载。");}
            }
        }
        _=>bail!("无效的服务操作"),
    }Ok(())
}
#[cfg(target_os="windows")]
fn platform(action:&str,home:&Path,exe:&Path)->Result<()> {
    let path=home.join("service").join("ling-task.xml");
    match action {
        "install"=>{
            std::fs::create_dir_all(path.parent().unwrap())?;
            let user=format!("{}\\{}",std::env::var("USERDOMAIN")?,std::env::var("USERNAME")?);
            let args=format!("daemon --home \"{}\"",home.to_string_lossy());
            let task=format!("<?xml version=\"1.0\" encoding=\"UTF-16\"?><Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"><Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{0}</UserId></LogonTrigger></Triggers><Principals><Principal id=\"Author\"><UserId>{0}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>true</StartWhenAvailable><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure></Settings><Actions Context=\"Author\"><Exec><Command>{1}</Command><Arguments>{2}</Arguments></Exec></Actions></Task>",xml(&user),xml(&exe.to_string_lossy()),xml(&args));
            let mut bytes=vec![0xff,0xfe];for word in task.encode_utf16(){bytes.extend_from_slice(&word.to_le_bytes());}
            ling_store::private_write(&path,&bytes)?;
            run("schtasks.exe",&["/Create","/TN","LING","/XML",path.to_str().context("服务路径不是有效文字")?,"/F"])?;
            run("schtasks.exe",&["/Run","/TN","LING"])?;println!("已安装 LING 登录启动任务，失败后每分钟尝试重启。");
        }
        "uninstall"=>{if path.exists(){let _=Command::new("schtasks.exe").args(["/End","/TN","LING"]).output();run("schtasks.exe",&["/Delete","/TN","LING","/F"])?;std::fs::remove_file(path)?;}println!("已卸载 LING 登录启动任务。");}
        "status"=>{if !path.exists(){println!("尚未安装 LING 登录启动任务。");}else{println!("{}",run("schtasks.exe",&["/Query","/TN","LING","/V","/FO","LIST"])?);}}
        _=>bail!("无效的服务操作"),
    }Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step2_service_xml_escapes_paths(){assert_eq!(xml("A&B<\"'>"),"A&amp;B&lt;&quot;&apos;&gt;");}
}
