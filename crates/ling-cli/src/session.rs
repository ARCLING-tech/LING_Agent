use anyhow::{Context,Result};
use serde::{Deserialize,Serialize};
use std::{fs::{self,File,OpenOptions},path::{Path,PathBuf}};

#[derive(Clone,Serialize,Deserialize)]
pub struct Pending {pub id:String,pub text:String}
#[derive(Default,Serialize,Deserialize)]
#[serde(default)]
struct Saved {text:String,pending:Vec<Pending>}
pub struct Session {path:PathBuf,lock_path:PathBuf,lock:File,saved:Saved}
fn lock(path:&Path)->Result<File> {
    let mut options=OpenOptions::new();options.read(true).write(true).create(true);
    #[cfg(unix)] {use std::os::unix::fs::OpenOptionsExt;options.mode(0o600);}
    Ok(options.open(path)?)
}
impl Session {
    pub fn open(home:&Path)->Result<Self> {
        let dir=home.join("cli-drafts");fs::create_dir_all(&dir)?;
        let mut files:Vec<_>=fs::read_dir(&dir)?.filter_map(Result::ok).map(|e|e.path()).filter(|p|p.extension().is_some_and(|s|s=="json")).collect();
        files.sort_by_key(|p|std::cmp::Reverse(fs::metadata(p).and_then(|m|m.modified()).ok()));
        for path in files {
            let lock_path=path.with_extension("lock");let lock=lock(&lock_path)?;
            if lock.try_lock().is_err(){continue;}
            let saved=serde_json::from_slice(&fs::read(&path)?).with_context(||format!("草稿文件无法读取：{}",path.display()))?;
            return Ok(Self{path,lock_path,lock,saved});
        }
        let path=dir.join(format!("{}.json",uuid::Uuid::new_v4()));let lock_path=path.with_extension("lock");let lock=lock(&lock_path)?;
        lock.try_lock().context("无法锁定本窗口的草稿文件")?;
        Ok(Self{path,lock_path,lock,saved:Saved::default()})
    }
    fn save(&self)->Result<()> {ling_store::private_write(&self.path,&serde_json::to_vec(&self.saved)?)}
    pub fn text(&self)->&str {&self.saved.text}
    pub fn pending(&self)->Option<&Pending>{self.saved.pending.first()}
    pub fn set_text(&mut self,text:&str)->Result<()> {
        if self.saved.text!=text{self.saved.text=text.into();self.save()?;}Ok(())
    }
    pub fn enqueue(&mut self,text:String,draft:&str)->Result<()> {
        self.saved.text=draft.into();self.saved.pending.push(Pending{id:uuid::Uuid::new_v4().to_string(),text});self.save()
    }
    pub fn acknowledge(&mut self)->Result<()> {if !self.saved.pending.is_empty(){self.saved.pending.remove(0);self.save()?;}Ok(())}
    pub fn restore_pending(&mut self)->Result<()> {
        let mut text=self.saved.pending.iter().map(|p|p.text.as_str()).collect::<Vec<_>>().join("\n\n");
        if !self.saved.text.is_empty(){if !text.is_empty(){text.push_str("\n\n");}text.push_str(&self.saved.text);}
        self.saved.pending.clear();self.saved.text=text;self.save()
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if self.saved.text.is_empty()&&self.saved.pending.is_empty(){let _=fs::remove_file(&self.path);}
        let _=self.lock.unlock();
        if !self.path.exists(){let _=fs::remove_file(&self.lock_path);}
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn draft_pending_recovery_and_window_isolation() {
        let dir=tempfile::tempdir().unwrap();let mut a=Session::open(dir.path()).unwrap();a.set_text("草稿🙂").unwrap();a.enqueue("已按发送但尚未确认".into(),"另一段草稿").unwrap();let id=a.pending().unwrap().id.clone();
        let b=Session::open(dir.path()).unwrap();assert_ne!(a.path,b.path);drop(b);drop(a);
        let mut recovered=Session::open(dir.path()).unwrap();assert_eq!(recovered.text(),"另一段草稿");assert_eq!(recovered.pending().unwrap().id,id);recovered.acknowledge().unwrap();assert!(recovered.pending().is_none());
        recovered.set_text("").unwrap();let path=recovered.path.clone();drop(recovered);assert!(!path.exists());
    }
}
