use super::stream::Stream;
use crate::media::audio::sender::BLOCK;
use anyhow::{Context, Result};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
pub(crate) type Samples = Arc<dyn Fn([f32; BLOCK * 2], Instant) + Send + Sync>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub id: String,
}
impl Endpoint {
    pub fn name(&self) -> String {
        "Mac 系統音訊".into()
    }
}
#[derive(Default)]
pub(crate) struct Change {
    pub refresh: bool,
    pub rebuild: bool,
}
pub(crate) struct Devices;
impl Devices {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
    pub fn changes(&self, _: Option<&str>) -> Change {
        Change::default()
    }
    pub fn endpoint(&self, _: Option<&str>) -> Result<Option<Endpoint>> {
        Ok(Some(Endpoint {
            id: "system".into(),
        }))
    }
    pub fn list(&self) -> Result<Vec<Endpoint>> {
        Ok(self.endpoint(None)?.into_iter().collect())
    }
}
pub(crate) struct Capture {
    stream: Stream,
    samples: Samples,
    last: Option<Instant>,
}
pub(crate) fn open(_: &Endpoint, samples: Samples) -> Result<Capture> {
    let all = super::capture::screens()?;
    let screen = all
        .iter()
        .find(|s| s.primary)
        .or_else(|| all.first())
        .context("找不到顯示器")?;
    Ok(Capture {
        stream: Stream::open(screen.device_name.parse()?, (2, 2), true, false, false)?,
        samples,
        last: None,
    })
}
impl Capture {
    pub fn producing(&self) -> bool {
        self.last
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
    }
    pub fn poll(&mut self) -> Result<()> {
        for _ in 0..20 {
            let mut block = [0.0; BLOCK * 2];
            if !self.stream.audio(&mut block)? {
                break;
            }
            let now = Instant::now();
            (self.samples)(block, now);
            self.last = Some(now);
        }
        Ok(())
    }
}
