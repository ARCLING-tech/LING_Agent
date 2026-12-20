use anyhow::Result;
use chrono::Timelike;
use ling_memory::Memory;
use ling_store::{Clock, Store};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub enum Job { Extract, Tick }
pub fn start(memory:Memory,store:Store,clock:Clock,stop:CancellationToken)->mpsc::UnboundedSender<Job> {
    let (tx,mut rx)=mpsc::unbounded_channel();
    let _=tx.send(Job::Extract);
    tokio::spawn(async move {
        loop {
            let mut extract=false;let mut tick=false;
            let job=tokio::select!{_=stop.cancelled()=>break,job=rx.recv()=>job};
            let Some(job)=job else{break;};
            match job {Job::Extract=>extract=true,Job::Tick=>tick=true}
            while let Ok(job)=rx.try_recv(){match job {Job::Extract=>extract=true,Job::Tick=>tick=true}}
            if extract && let Err(e)=extract_new(&memory,&store,stop.clone()).await {
                let _=store.log(&format!("自动记忆未完成：{e}"));
            }
            if tick && let Err(e)=daily(&memory,&store,&clock,stop.clone()).await {
                let _=store.log(&format!("每日记忆整理未完成：{e}"));
            }
        }
    });tx
}
async fn extract_new(memory:&Memory,store:&Store,cancel:CancellationToken)->Result<()> {
    let records=store.all_records()?;
    let end=records.iter().rev().find(|r|r.kind=="turn_done"&&r.data["interrupted"]==false&&r.data["error"].is_null()).map_or(0,|r|r.seq);
    let cursor=store.meta("memory_extract_cursor")?.and_then(|s|s.parse::<u64>().ok()).unwrap_or(0);
    if end<=cursor {return Ok(());}
    let mut chunk=String::new();let mut last=cursor;
    for r in records.iter().filter(|r|r.seq>cursor&&r.seq<=end&&matches!(r.kind.as_str(),"user"|"assistant")) {
        let line=format!("[{} {} #{}] {}\n",r.time,r.kind,r.seq,r.data["text"].as_str().unwrap_or_default());
        if !chunk.is_empty()&&chunk.chars().count()+line.chars().count()>24000 {
            memory.maintain(&chunk,false,cancel.clone()).await?;
            store.set_meta("memory_extract_cursor",&last.to_string())?;chunk.clear();
        }
        chunk.push_str(&line);last=r.seq;
    }
    if !chunk.is_empty() {memory.maintain(&chunk,false,cancel).await?;}
    store.set_meta("memory_extract_cursor",&end.to_string())?;Ok(())
}
async fn daily(memory: &Memory, store: &Store, clock: &Clock, cancel: CancellationToken) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    daily_at(store, clock, now, memory.maintain("", true, cancel)).await
}

async fn daily_at(
    store: &Store, clock: &Clock, now: i64,
    maintain: impl Future<Output = Result<()>>,
) -> Result<()> {
    let local = clock.local(now);
    if local.hour() < 3 { return Ok(()); }
    let last = store.meta("memory_last_dream")?.and_then(|s| s.parse::<i64>().ok());
    if last.is_some_and(|last| clock.local(last).date_naive() == local.date_naive()) {
        return Ok(());
    }
    let day = local.format("%Y-%m-%d").to_string();
    let attempts = store.meta("memory_dream_attempts")?
        .and_then(|saved| {
            let (date, count) = saved.split_once(' ')?;
            (date == day).then(|| count.parse::<u8>().ok()).flatten()
        }).unwrap_or(0);
    if attempts >= 3 { return Ok(()); }
    store.set_meta("memory_dream_attempts", &format!("{day} {}", attempts + 1))?;
    maintain.await?;
    store.set_meta("memory_last_dream", &now.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test]
    async fn daily_catches_up_retries_and_marks_only_success() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), "")?;
        let clock = Clock::new(&ling_store::Schedule { timezone: "UTC".into(), ..Default::default() })?;
        let at = |day, hour| chrono::Utc.with_ymd_and_hms(2026, 12, day, hour, 1, 0).unwrap().timestamp();
        let unexpected = || async { panic!("不该运行记忆整理") };
        daily_at(&store, &clock, at(8, 2), unexpected()).await?;
        for _ in 0..3 {
            assert!(daily_at(&store, &clock, at(8, 4), async { anyhow::bail!("模拟暂时失败") }).await.is_err());
            assert!(store.meta("memory_last_dream")?.is_none());
        }
        let store = Store::open(dir.path(), "")?;
        daily_at(&store, &clock, at(8, 5), unexpected()).await?;
        assert!(daily_at(&store, &clock, at(9, 20), async { anyhow::bail!("第一次失败") }).await.is_err());
        daily_at(&store, &clock, at(9, 21), async { Ok(()) }).await?;
        assert_eq!(store.meta("memory_last_dream")?, Some(at(9, 21).to_string()));
        daily_at(&store, &clock, at(9, 22), unexpected()).await?;
        daily_at(&store, &clock, at(10, 3), async { Ok(()) }).await?;
        assert_eq!(store.meta("memory_last_dream")?, Some(at(10, 3).to_string()));
        Ok(())
    }
}
