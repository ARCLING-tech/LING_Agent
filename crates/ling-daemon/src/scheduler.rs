use anyhow::{Result, ensure};
use chrono::{Datelike, Timelike};
use ling_store::{Clock, Store};

struct Cron {fields:Vec<Vec<u32>>}
impl Cron {
    fn parse(text:&str)->Result<Self> {
        let parts:Vec<_>=text.split_whitespace().collect();ensure!(parts.len()==5,"cron需要5段：分 时 日 月 星期");
        let mut fields=Vec::new();
        for (i,(min,max)) in [(0,59),(0,23),(1,31),(1,12),(0,7)].into_iter().enumerate() {
            let mut values=Vec::new();
            for part in parts[i].split(',') {
                let (base,step)=if let Some((base,step))=part.split_once('/') {(base,step.parse::<u32>()?)}else{(part,1)};
                ensure!(step>0&&step<=max+1,"cron步长超出范围");
                let (lo,hi)=if base=="*" {(min,if i==4 {6}else{max})}else if let Some((lo,hi))=base.split_once('-'){(lo.parse()?,hi.parse()?)}else{let n=base.parse()?;(n,if part.contains('/') {max}else{n})};
                ensure!(lo>=min&&hi<=max&&lo<=hi,"cron数值超出范围");
                for n in (lo..=hi).step_by(step as usize) {values.push(if i==4&&n==7 {0}else{n});}
            }
            values.sort_unstable();values.dedup();fields.push(values);
        }
        Ok(Self{fields})
    }
    fn matches(&self,clock:&Clock,time:i64)->bool {
        let t=clock.local(time);let f=&self.fields;
        let dom=f[2].contains(&t.day());let dow=f[4].contains(&t.weekday().num_days_from_sunday());
        let day=if f[2].len()==31 {dow}else if f[4].len()==7 {dom}else{dom||dow};
        f[0].contains(&t.minute())&&f[1].contains(&t.hour())&&f[3].contains(&t.month())&&day
    }
}
pub fn next_run(cron:&str,clock:&Clock,after:i64)->Result<i64> {
    let cron=Cron::parse(cron)?;let first=after.div_euclid(60)*60+60;
    // 八年覆盖闰日和跨世纪的一次闰年缺口。
    for time in (first..first+8*366*86400).step_by(60) {if cron.matches(clock,time){return Ok(time);}}
    anyhow::bail!("cron在未来八年没有有效日期")
}
pub fn tick(store:&Store,clock:&Clock,now:i64,startup:bool)->Result<()> {
    for s in store.schedules()? {
        if s.next_run>now {continue;}
        let missed=startup&&s.next_run<now.div_euclid(60)*60;
        let text=if missed&&s.recurring {store.log(&format!("定时任务 {} 错过 {}，不补跑",s.id,clock.local(s.next_run)))?;None}
        else {Some(format!("[定时任务 {}] {}{}",s.id,s.prompt,if missed {format!("\n本该在 {} 时运行；守护进程启动后补跑。",clock.local(s.next_run))}else{String::new()}))};
        let next=if s.recurring {Some(next_run(&s.cron,clock,now)?)}else{None};
        store.fire_schedule(&s,next,text.as_deref())?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step2_cron_ranges_weekdays_and_leap_day() {
        let clock=Clock::new(&ling_store::Schedule{quiet_hours:"23:00-08:00".into(),timezone:"UTC".into()}).unwrap();
        let now=chrono::DateTime::parse_from_rfc3339("2026-11-19T10:00:00Z").unwrap().timestamp();
        assert_eq!(clock.local(next_run("*/2 * * * *",&clock,now).unwrap()).minute(),2);
        assert_eq!(clock.local(next_run("0 9 * * 7",&clock,now).unwrap()).weekday(),chrono::Weekday::Sun);
        assert_eq!(clock.local(next_run("0 9 29 2 *",&clock,now).unwrap()).year(),2028);
        assert!(Cron::parse("60 * * * *").is_err());assert!(Cron::parse("*/0 * * * *").is_err());
    }
}
