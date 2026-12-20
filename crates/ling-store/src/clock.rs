use crate::Schedule;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, Local, Timelike, Utc};

#[derive(Clone)]
pub struct Clock { zone: Option<chrono_tz::Tz>, start:u32, end:u32 }
impl Clock {
    pub fn new(config:&Schedule)->Result<Self> {
        let (start,end)=config.quiet_hours.split_once('-').context("安静时间格式应为23:00-08:00")?;
        fn minute(s:&str)->Result<u32> {
            let (h,m)=s.split_once(':').context("时间格式应为HH:MM")?;
            let h:u32=h.parse()?;let m:u32=m.parse()?;ensure!(h<24&&m<60,"时间超出范围");Ok(h*60+m)
        }
        let zone=if config.timezone.is_empty(){None}else{Some(config.timezone.parse().map_err(|_|anyhow::anyhow!("时区无效，请用Asia/Taipei这类名称"))?)};
        Ok(Self{zone,start:minute(start)?,end:minute(end)?})
    }
    pub fn local(&self,now:i64)->DateTime<FixedOffset> {
        let time=DateTime::<Utc>::from_timestamp(now,0).unwrap_or_else(Utc::now);
        match self.zone {Some(zone)=>time.with_timezone(&zone).fixed_offset(),None=>time.with_timezone(&Local).fixed_offset()}
    }
    fn quiet(&self,now:i64)->bool {
        let time=self.local(now);let m=time.hour()*60+time.minute();
        if self.start>self.end {m>=self.start||m<self.end}else{m>=self.start&&m<self.end}
    }
    pub fn deferred_until(&self,now:i64,last_user:i64,proactive:bool,ignore:bool)->Option<i64> {
        if !proactive||ignore||(last_user>0&&now.saturating_sub(last_user)<=1800)||!self.quiet(now){return None;}
        let mut next=now.div_euclid(60)*60+60;
        while self.quiet(next) {next+=60;}
        Some(next)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn step2_quiet_hours_and_user_override() {
        let clock=Clock::new(&Schedule{quiet_hours:"23:00-08:00".into(),timezone:"Asia/Taipei".into()}).unwrap();
        let now=DateTime::parse_from_rfc3339("2026-11-19T23:15:00+08:00").unwrap().timestamp();
        let release=clock.deferred_until(now,0,true,false).unwrap();assert_eq!(clock.local(release).format("%H:%M").to_string(),"08:00");
        assert!(clock.deferred_until(now,now-60,true,false).is_none());assert!(clock.deferred_until(now,0,true,true).is_none());assert!(clock.deferred_until(now,0,false,false).is_none());
    }
}
