use crate::Store;
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use rusqlite::{params, Row};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String, pub title: String, pub description: String, pub cwd: String,
    pub state: String, pub created_at: i64, pub started_at: Option<i64>, pub ended_at: Option<i64>,
    pub plan: Value, pub activity: String, pub result: String, pub ignore_quiet_hours: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledTask {
    pub id: String, pub cron: String, pub prompt: String, pub recurring: bool,
    pub ignore_quiet_hours: bool, pub next_run: i64,
}
fn task(row: &Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task { id: format!("t{}",row.get::<_,i64>(0)?), title:row.get(1)?,description:row.get(2)?,cwd:row.get(3)?,state:row.get(4)?,created_at:row.get(5)?,started_at:row.get(6)?,ended_at:row.get(7)?,plan:serde_json::from_str(&row.get::<_,String>(8)?).unwrap_or(json!([])),activity:row.get(9)?,result:row.get(10)?,ignore_quiet_hours:row.get(11)? })
}
fn schedule(row: &Row<'_>) -> rusqlite::Result<ScheduledTask> {
    Ok(ScheduledTask { id:format!("s{}",row.get::<_,i64>(0)?),cron:row.get(1)?,prompt:row.get(2)?,recurring:row.get(3)?,ignore_quiet_hours:row.get(4)?,next_run:row.get(5)? })
}
fn number(id:&str,prefix:char)->Result<i64> {
    let n=id.strip_prefix(prefix).context("编号前缀不正确")?.parse::<i64>()?;
    ensure!(n>0,"编号必须大于零"); Ok(n)
}
impl Store {
    pub fn create_task(&self,title:&str,description:&str,cwd:&str,ignore_quiet_hours:bool)->Result<Task> {
        ensure!(!title.trim().is_empty()&&!description.trim().is_empty(),"任务标题和说明不能为空");
        let inner=self.inner.lock().unwrap();
        inner.db.execute("INSERT INTO tasks(title,description,cwd,state,created_at,plan,activity,result,ignore_quiet_hours) VALUES(?1,?2,?3,'queued',?4,'[]','','',?5)",params![self.redact(title),self.redact(description),cwd,Utc::now().timestamp(),ignore_quiet_hours])?;
        Ok(inner.db.query_row("SELECT * FROM tasks WHERE id=?1",[inner.db.last_insert_rowid()],task)?)
    }
    pub fn task(&self,id:&str)->Result<Task> {
        let inner=self.inner.lock().unwrap();
        inner.db.query_row("SELECT * FROM tasks WHERE id=?1",[number(id,'t')?],task).context("找不到这个任务")
    }
    pub fn tasks(&self)->Result<Vec<Task>> {
        let inner=self.inner.lock().unwrap();
        Ok(inner.db.prepare("SELECT * FROM tasks WHERE state IN ('queued','running','waiting_user') OR id IN (SELECT id FROM tasks ORDER BY id DESC LIMIT 50) ORDER BY id")?.query_map([],task)?.collect::<Result<_,_>>()?)
    }
    pub fn update_task(&self,t:&Task)->Result<()> {
        let inner=self.inner.lock().unwrap();
        inner.db.execute("UPDATE tasks SET state=?2,started_at=?3,ended_at=?4,plan=?5,activity=?6,result=?7 WHERE id=?1",params![number(&t.id,'t')?,t.state,t.started_at,t.ended_at,t.plan.to_string(),self.redact(&t.activity),self.redact(&t.result)])?; Ok(())
    }
    pub fn recover_tasks(&self)->Result<Vec<String>> {
        let inner=self.inner.lock().unwrap();
        let ids=inner.db.prepare("SELECT id FROM tasks WHERE state IN ('queued','running','waiting_user') ORDER BY id")?.query_map([],|r|Ok(format!("t{}",r.get::<_,i64>(0)?)))?.collect::<Result<Vec<_>,_>>()?;
        inner.db.execute("UPDATE tasks SET state='interrupted',ended_at=?1,activity='守护进程重启，任务已中断' WHERE state IN ('queued','running','waiting_user')",[Utc::now().timestamp()])?; Ok(ids)
    }
    pub fn task_store(&self,id:&str)->Result<Self> {
        self.task(id)?; let mut store=self.clone();store.task_id=Some(id.into());Ok(store)
    }
    pub fn create_schedule(&self,cron:&str,prompt:&str,recurring:bool,ignore:bool,next_run:i64)->Result<ScheduledTask> {
        ensure!(!prompt.trim().is_empty(),"提醒内容不能为空");
        let inner=self.inner.lock().unwrap();
        inner.db.execute("INSERT INTO schedules(cron,prompt,recurring,ignore_quiet_hours,next_run) VALUES(?1,?2,?3,?4,?5)",params![cron,self.redact(prompt),recurring,ignore,next_run])?;
        Ok(inner.db.query_row("SELECT * FROM schedules WHERE id=?1",[inner.db.last_insert_rowid()],schedule)?)
    }
    pub fn schedules(&self)->Result<Vec<ScheduledTask>> {
        let inner=self.inner.lock().unwrap();
        Ok(inner.db.prepare("SELECT * FROM schedules ORDER BY id")?.query_map([],schedule)?.collect::<Result<_,_>>()?)
    }
    pub fn delete_schedule(&self,id:&str)->Result<()> {
        let inner=self.inner.lock().unwrap();
        ensure!(inner.db.execute("DELETE FROM schedules WHERE id=?1",[number(id,'s')?])?>0,"找不到这个定时任务"); Ok(())
    }
    pub fn fire_schedule(&self,s:&ScheduledTask,next:Option<i64>,text:Option<&str>)->Result<()> {
        let mut inner=self.inner.lock().unwrap(); let tx=inner.db.transaction()?;
        if let Some(next)=next { tx.execute("UPDATE schedules SET next_run=?2 WHERE id=?1",params![number(&s.id,'s')?,next])?; }
        else { tx.execute("DELETE FROM schedules WHERE id=?1",[number(&s.id,'s')?])?; }
        if let Some(text)=text { tx.execute("INSERT INTO inbox(text,ignore_quiet_hours) VALUES(?1,?2)",params![self.redact(text),s.ignore_quiet_hours])?; }
        tx.commit()?;Ok(())
    }
    pub fn pending_triggers(&self)->Result<Vec<(i64,String,bool)>> {
        let inner=self.inner.lock().unwrap();
        Ok(inner.db.prepare("SELECT id,text,ignore_quiet_hours FROM inbox ORDER BY id")?.query_map([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?.collect::<Result<_,_>>()?)
    }
    pub fn acknowledge_trigger(&self,id:i64)->Result<()> { self.inner.lock().unwrap().db.execute("DELETE FROM inbox WHERE id=?1",[id])?;Ok(()) }
    pub fn defer(&self,text:&str,release_at:i64)->Result<()> {
        self.inner.lock().unwrap().db.execute("INSERT INTO deliveries(text,release_at) VALUES(?1,?2)",params![self.redact(text),release_at])?;Ok(())
    }
    pub fn release_deliveries(&self, now: i64) -> Result<Vec<String>> {
        let mut inner = self.inner.lock().unwrap();
        let tx = inner.db.transaction()?;
        let rows = tx.prepare("SELECT text FROM deliveries WHERE release_at<=?1 AND released=0 ORDER BY id")?
            .query_map([now], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
            tx.execute("DELETE FROM deliveries WHERE release_at<=?1", [now])?;
        tx.commit()?;
        Ok(rows)
    }
    pub fn set_last_user(&self,now:i64)->Result<()> {
        self.inner.lock().unwrap().db.execute("INSERT INTO meta(key,value) VALUES('last_user',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[now.to_string()])?;Ok(())
    }
    pub fn last_user(&self)->i64 {
        self.inner.lock().unwrap().db.query_row("SELECT value FROM meta WHERE key='last_user'",[],|r|r.get::<_,String>(0)).ok().and_then(|v|v.parse().ok()).unwrap_or(0)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step2_persistence_recovery_and_due_delivery() {
        let d=tempfile::tempdir().unwrap();let store=Store::open(d.path(),"").unwrap();
        let t=store.create_task("活","说明",".",false).unwrap();
        store.task_store(&t.id).unwrap().append("assistant",json!({"text":"报告"})).unwrap();
        assert!(store.history(None,20).unwrap().is_empty());
        let s=store.create_schedule("* * * * *","提醒",false,false,1).unwrap();
        store.fire_schedule(&s,None,Some("提醒")).unwrap();store.defer("暂缓",8).unwrap();drop(store);
        let store=Store::open(d.path(),"").unwrap();assert_eq!(store.recover_tasks().unwrap(),vec!["t1"]);
        assert_eq!(store.task("t1").unwrap().state,"interrupted");assert_eq!(store.create_task("活2","说明",".",false).unwrap().id,"t2");
        assert!(store.schedules().unwrap().is_empty());assert_eq!(store.pending_triggers().unwrap().len(),1);
        assert!(store.release_deliveries(7).unwrap().is_empty());
        assert_eq!(store.release_deliveries(8).unwrap(), vec!["暂缓"]);
    }

}
