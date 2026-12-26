//! All meters by name and tags, and the two forms they are read in.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bson::Document;

use super::{Counter, Distribution, Gauge, Tags, float};
use crate::java::number;

static REGISTRY: Mutex<Registry> = Mutex::new(Registry { groups: BTreeMap::new(), readers: Vec::new() });
static READING: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Counter,
    Gauge,
    Summary,
    Histogram,
    /// `Info` of the Prometheus client, which Micrometer makes of a gauge whose name ends with
    /// `.info`: shown as a gauge whose value is always `1`.
    Info,
}

impl Family {
    /// The type that the text format shows.
    fn shown(self) -> String {
        if self == Self::Info { "gauge".to_owned() } else { format!("{self:?}").to_lowercase() }
    }
}

#[derive(Debug, Clone)]
pub enum Meter {
    Counter(Arc<Counter>),
    Gauge(Arc<Gauge>),
    Distribution(Arc<Distribution>),
}

impl Meter {
    pub fn counter(&self) -> Option<Arc<Counter>> {
        if let Self::Counter(counter) = self { Some(counter.clone()) } else { None }
    }

    pub fn gauge(&self) -> Option<Arc<Gauge>> {
        if let Self::Gauge(gauge) = self { Some(gauge.clone()) } else { None }
    }

    pub fn distribution(&self) -> Option<Arc<Distribution>> {
        if let Self::Distribution(distribution) = self { Some(distribution.clone()) } else { None }
    }
}

macro_rules! from_handle {
    ($($kind:ident),*) => {$(
        impl From<Arc<$kind>> for Meter {
            fn from(meter: Arc<$kind>) -> Self {
                Self::$kind(meter)
            }
        }
    )*};
}
from_handle!(Counter, Gauge, Distribution);

struct Registry {
    groups: BTreeMap<String, Group>,
    /// Run before the meters are read, to set those that are only looked up then.
    readers: Vec<Reader>,
}

struct Reader {
    period: Duration,
    last_run: Option<Instant>,
    read: Box<dyn FnMut() + Send>,
}

/// The meters with one name.
struct Group {
    family: Family,
    /// The description; Micrometer shows `" "` for a meter without one.
    help: &'static str,
    series: Vec<Series>,
}

struct Series {
    /// `key="value",` per tag, in the order of their keys.
    tags: String,
    ftdc_name: String,
    meter: Meter,
}

/// The meter with this name and these tags, which `new` makes if there is none yet.
pub fn meter<M>(name: &str, unit: &str, tags: Tags, family: Family, get: fn(&Meter) -> Option<Arc<M>>, new: impl Fn() -> M) -> Arc<M>
where
    Arc<M>: Into<Meter>,
{
    let mut tags = tags.to_vec();
    tags.sort_unstable();
    let escape = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    let key: String = tags.iter().map(|(key, value)| format!("{key}=\"{}\",", escape(value))).collect();
    let mut registry = lock();
    let group =
        registry.groups.entry(prometheus_name(name, unit, family)).or_insert_with(|| Group { family, help: " ", series: Vec::new() });
    if let Some(found) = group.series.iter().find(|series| series.tags == key).and_then(|series| get(&series.meter)) {
        return found;
    }
    let meter = Arc::new(new());
    let tags: Vec<String> = tags.iter().map(|(key, value)| format!("tag({key}={value})")).collect();
    group.series.push(Series { tags: key, ftdc_name: format!("mongot,{name}.[{}]", tags.join(",")), meter: meter.clone().into() });
    meter
}

/// An info meter with this description and these tags.
pub fn info(name: &str, help: &'static str, tags: Tags) {
    meter(name, "", tags, Family::Info, Meter::gauge, Default::default).set(1.0);
    if let Some(group) = lock().groups.get_mut(&prometheus_name(name, "", Family::Info)) {
        group.help = help;
    }
}

/// Runs `read` before the meters are read, if it did not run for `period`.
pub fn before_reading(period: Duration, read: impl FnMut() + Send + 'static) {
    lock().readers.push(Reader { period, last_run: None, read: Box::new(read) });
}

/// Removes the meters with this tag.
pub fn forget(key: &str, value: &str) {
    forget_all(&[(key, value)]);
}

/// Removes the meters with all these tags.
pub fn forget_all(tags: Tags) {
    let tags: Vec<String> = tags.iter().map(|(key, value)| format!("{key}=\"{value}\",")).collect();
    let mut registry = lock();
    registry.groups.values_mut().for_each(|group| group.series.retain(|series| !tags.iter().all(|tag| series.tags.contains(tag))));
    registry.groups.retain(|_, group| !group.series.is_empty());
}

/// Every meter in the Prometheus text format.
pub fn render() -> String {
    read();
    let mut text = String::new();
    for (name, group) in &lock().groups {
        // Writing to a string cannot fail.
        group.render(name, &mut text).unwrap_or_default();
    }
    text
}

/// The current value of every meter by its name in FTDC (`FtdcScheduledReporter`).
pub fn sample() -> Document {
    read();
    let registry = lock();
    let mut sample = Document::new();
    for series in registry.groups.values().flat_map(|group| &group.series) {
        let name = &series.ftdc_name;
        match &series.meter {
            Meter::Counter(counter) => drop(sample.insert(name, shown(counter.get()))),
            Meter::Gauge(gauge) => drop(sample.insert(name, gauge.get())),
            Meter::Distribution(distribution) => {
                let (count, sum) = (distribution.count(), distribution.sum());
                let [total, max, mean] = if name.contains("tag(timeUnit=") {
                    ["totalTimeSeconds", "maxTimeSeconds", "meanTimeSeconds"]
                } else {
                    ["total", "max", "mean"]
                };
                sample.insert(format!("{name}.count"), count.cast_signed());
                sample.insert(format!("{name}.{total}"), sum);
                sample.insert(format!("{name}.{max}"), distribution.max());
                sample.insert(format!("{name}.{mean}"), if count == 0 { 0.0 } else { sum / shown(count) });
                let quantiles = distribution
                    .quantiles()
                    .map(|(quantile, value)| (format!("{name}.percentiles.{:.0}th", quantile * 100.0), value.into()));
                sample.extend(quantiles);
            }
        }
    }
    sample
}

impl Group {
    fn render(&self, name: &str, text: &mut String) -> std::fmt::Result {
        writeln!(text, "# HELP mongot_{name} {}\n# TYPE mongot_{name} {}", self.help, self.family.shown())?;
        for Series { tags, meter, .. } in &self.series {
            match meter {
                Meter::Counter(counter) => line(text, name, "", tags, &number(shown(counter.get())))?,
                Meter::Gauge(_) if self.family == Family::Info => line(text, name, "", tags, "1")?,
                Meter::Gauge(gauge) => line(text, name, "", tags, &number(gauge.get()))?,
                Meter::Distribution(distribution) => {
                    for (quantile, value) in distribution.quantiles() {
                        line(text, name, "", &format!("{tags}quantile=\"{quantile}\","), &number(value))?;
                    }
                    for (bound, count) in distribution.ranges() {
                        let bound = if bound.is_infinite() { "+Inf".to_owned() } else { number(bound) };
                        line(text, name, "_bucket", &format!("{tags}le=\"{bound}\","), &count.to_string())?;
                    }
                    line(text, name, "_count", tags, &distribution.count().to_string())?;
                    line(text, name, "_sum", tags, &number(distribution.sum()))?;
                }
            }
        }
        if !matches!(self.family, Family::Summary | Family::Histogram) {
            return Ok(());
        }
        writeln!(text, "# HELP mongot_{name}_max  \n# TYPE mongot_{name}_max gauge")?;
        for series in &self.series {
            let max = series.meter.distribution().map_or(0.0, |distribution| distribution.max());
            line(text, name, "_max", &series.tags, &number(max))?;
        }
        Ok(())
    }
}

/// The name of every meter with its type and the keys of its tags.
#[cfg(test)]
pub fn describe() -> Vec<(String, String)> {
    let keys = |series: &Series| {
        series.ftdc_name.split("tag(").skip(1).filter_map(|tag| tag.split_once('=')).map(|(key, _)| key.to_owned()).collect()
    };
    let shape = |group: &Group| {
        let mut keys: Vec<String> = group.series.first().map(keys).unwrap_or_default();
        keys.sort();
        format!("{} {}", group.family.shown(), keys.join(",")).trim_end().to_owned()
    };
    lock().groups.iter().map(|(name, group)| (format!("mongot_{name}"), shape(group))).collect()
}

fn line(text: &mut String, name: &str, suffix: &str, tags: &str, value: &str) -> std::fmt::Result {
    let tags = tags.trim_end_matches(',');
    let (open, close) = if tags.is_empty() { ("", "") } else { ("{", "}") };
    writeln!(text, "mongot_{name}{suffix}{open}{tags}{close} {value}")
}

fn shown(count: u64) -> f64 {
    float(usize::try_from(count).unwrap_or(usize::MAX))
}

/// `PrometheusNamingConvention`: what is not a letter, digit or underscore is an underscore.
fn prometheus_name(name: &str, unit: &str, family: Family) -> String {
    let mut name = name.replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_");
    if !unit.is_empty() && !name.ends_with(&format!("_{unit}")) {
        name = format!("{name}_{unit}");
    }
    if family == Family::Counter { format!("{name}_total") } else { name }
}

fn read() {
    // A reading waits for one that runs the readers, so that it shows the meters they update.
    let _reading = READING.lock().unwrap_or_else(PoisonError::into_inner);
    // The readers ask for meters, so they cannot run while the registry is locked.
    let mut readers = std::mem::take(&mut lock().readers);
    for reader in &mut readers {
        if reader.last_run.is_none_or(|last_run| last_run.elapsed() >= reader.period) {
            reader.last_run = Some(Instant::now());
            (reader.read)();
        }
    }
    lock().readers.extend(readers);
}

fn lock() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}
