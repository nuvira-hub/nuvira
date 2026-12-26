//! GNOME's monitor configuration (`org.gnome.Mutter.DisplayConfig` on the
//! session bus), to change a monitor's mode on Wayland, where no program can do
//! it by itself. A blocking API: the calls run on a small runtime of their own,
//! in a thread of their own (the callers are blocking tasks of the agent).
//!
//! The configuration is applied as *temporary* (method 1): GNOME does not save
//! it, and the original one is applied again by the agent when the session ends.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use ashpd::zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use ashpd::zbus::{Connection, Proxy};
use tracing::warn;

const DEST: &str = "org.gnome.Mutter.DisplayConfig";
/// `ApplyMonitorsConfig` method: not saved by GNOME.
const TEMPORARY: u32 = 1;
/// `layout-mode`: logical monitors in pixels, whatever their scale.
pub(crate) const LAYOUT_PHYSICAL: u32 = 2;

/// A mode a monitor can take.
#[derive(Debug, Clone)]
pub struct Mode {
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub refresh: f64,
    pub scales: Vec<f64>,
}

/// A monitor turned on: its modes, the current one, and its logical monitor.
#[derive(Debug, Clone)]
pub struct Monitor {
    pub connector: String,
    pub modes: Vec<Mode>,
    pub current: String,
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    /// Another monitor shows the same picture (one logical monitor for both).
    pub mirrored: bool,
}

impl Monitor {
    pub fn mode(&self, id: &str) -> Option<&Mode> {
        self.modes.iter().find(|m| m.id == id)
    }
}

/// A logical monitor: its place, and the monitors that show it (several when they
/// are mirrored), each with its mode.
#[derive(Debug, Clone, PartialEq)]
pub struct Logical {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    /// Connector and mode id.
    pub monitors: Vec<(String, String)>,
}

/// How the monitors turned on are laid out: all that `ApplyMonitorsConfig` takes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layout {
    pub logical: Vec<Logical>,
}

/// GNOME's configuration now.
#[derive(Debug, Clone)]
pub struct Current {
    serial: u32,
    pub monitors: Vec<Monitor>,
    pub layout: Layout,
    /// Logical sizes are in pixels, not divided by the scale (`layout-mode` 2).
    physical: bool,
    /// `layout-mode`, when a program can choose it: asked for again as it is.
    layout_mode: Option<u32>,
}

type Spec = (String, String, String, String);
type RawMode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type RawMonitor = (Spec, Vec<RawMode>, HashMap<String, OwnedValue>);
type RawLogical = (i32, i32, f64, u32, bool, Vec<Spec>, HashMap<String, OwnedValue>);
type State = (u32, Vec<RawMonitor>, Vec<RawLogical>, HashMap<String, OwnedValue>);
/// A logical monitor as `ApplyMonitorsConfig` takes it: x, y, scale, transform,
/// primary, and its monitors (connector, mode, properties).
type ApplyLogical = (i32, i32, f64, u32, bool, Vec<(String, String, HashMap<String, Value<'static>>)>);

fn blocking<T: Send + 'static>(f: impl AsyncFnOnce(Connection) -> Result<T> + Send + 'static) -> Result<T> {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(async move {
            let bus = tokio::time::timeout(Duration::from_secs(5), Connection::session())
                .await
                .map_err(|_| anyhow!("session bus: timed out"))??;
            tokio::time::timeout(Duration::from_secs(10), f(bus))
                .await
                .map_err(|_| anyhow!("GNOME did not answer"))?
        })
    })
    .join()
    .map_err(|_| anyhow!("display configuration thread"))?
}

async fn proxy(bus: &Connection) -> Result<Proxy<'static>> {
    let path: OwnedObjectPath = "/org/gnome/Mutter/DisplayConfig".try_into()?;
    Ok(Proxy::new(bus, DEST, path, DEST).await?)
}

async fn state(config: &Proxy<'static>) -> Result<Current> {
    let (serial, monitors, logical, properties): State =
        config.call("GetCurrentState", &()).await.context("GNOME's monitor configuration")?;
    let mut list = Vec::new();
    for l in &logical {
        for spec in &l.5 {
            let Some((_, modes, _)) = monitors.iter().find(|m| m.0.0 == spec.0) else { continue };
            let current = modes
                .iter()
                .find(|m| m.6.get("is-current").and_then(|v| bool::try_from(v).ok()).unwrap_or(false))
                .map(|m| m.0.clone());
            let Some(current) = current else { continue };
            list.push(Monitor {
                connector: spec.0.clone(),
                modes: modes
                    .iter()
                    .map(|m| Mode {
                        id: m.0.clone(),
                        width: m.1.max(0) as u32,
                        height: m.2.max(0) as u32,
                        refresh: m.3,
                        scales: m.5.clone(),
                    })
                    .collect(),
                current,
                x: l.0,
                y: l.1,
                scale: l.2,
                transform: l.3,
                primary: l.4,
                mirrored: l.5.len() > 1,
            });
        }
    }
    let mode_of = |connector: &str| list.iter().find(|m| m.connector == connector).map(|m| m.current.clone());
    let places = logical.iter().map(|l| {
        let monitors = l.5.iter().map(|spec| {
            let mode = mode_of(&spec.0).with_context(|| format!("no current mode of {}", spec.0))?;
            Ok((spec.0.clone(), mode))
        });
        let monitors = monitors.collect::<Result<_>>()?;
        Ok(Logical { x: l.0, y: l.1, scale: l.2, transform: l.3, primary: l.4, monitors })
    });
    let layout = Layout { logical: places.collect::<Result<_>>()? };
    let layout_mode = properties.get("layout-mode").and_then(|v| u32::try_from(v).ok());
    let choice = properties.get("supports-changing-layout-mode").and_then(|v| bool::try_from(v).ok());
    Ok(Current {
        serial,
        monitors: list,
        layout,
        physical: layout_mode == Some(LAYOUT_PHYSICAL),
        layout_mode: layout_mode.filter(|_| choice == Some(true)),
    })
}

/// GNOME lets programs change the monitors (not in every session: a remote
/// login of gnome-remote-desktop, for one), and says so.
pub fn available() -> bool {
    blocking(async |bus| {
        let config = proxy(&bus).await?;
        let allowed: bool = config.get_property("ApplyMonitorsConfigAllowed").await.unwrap_or(true);
        let now = state(&config).await?;
        Ok(allowed && !now.monitors.is_empty())
    })
    .unwrap_or(false)
}

/// The configuration now.
pub fn current() -> Result<Current> {
    blocking(async |bus| state(&proxy(&bus).await?).await)
}

/// The monitors turned on, the primary one first, then left to right.
pub fn monitors() -> Result<Vec<Monitor>> {
    let mut list = current()?.monitors;
    list.sort_by_key(|m| (!m.primary, m.x, m.y));
    Ok(list)
}

/// Puts `connector` in mode `mode_id`, the rest as in `base`, the layout before any
/// change (the person's): in its own mode there, `base` itself comes back, with its
/// places and scales. When the other monitors are no longer as in `base` (another
/// one is on, another session changed one, the person did) they stay as they are
/// now. The others move only when the new size asks for it (see [`changed`]).
pub fn set_mode(base: &Layout, connector: &str, mode_id: &str) -> Result<()> {
    let (base, connector, mode_id) = (base.clone(), connector.to_string(), mode_id.to_string());
    blocking(async move |bus| {
        let config = proxy(&bus).await?;
        let now = state(&config).await?;
        let wanted = plan(&base, &now, &connector, &mode_id)?;
        match apply(&config, &now, &wanted).await {
            Ok(()) => Ok(()),
            // A layout GNOME does not take: all of them in a row, that it always does.
            Err(e) => {
                let simple = in_a_row(&wanted, &now)?;
                if simple == wanted {
                    return Err(e);
                }
                warn!("{e:#}: the monitors laid out in a row");
                apply(&config, &now, &simple).await
            }
        }
    })
}

async fn apply(config: &Proxy<'static>, now: &Current, layout: &Layout) -> Result<()> {
    let logical: Vec<ApplyLogical> = layout
        .logical
        .iter()
        .map(|l| {
            let monitors = l.monitors.iter().map(|(c, mode)| (c.clone(), mode.clone(), HashMap::new()));
            (l.x, l.y, l.scale, l.transform, l.primary, monitors.collect())
        })
        .collect();
    let mut properties: HashMap<String, Value> = HashMap::new();
    if let Some(mode) = now.layout_mode {
        properties.insert("layout-mode".into(), Value::from(mode));
    }
    config
        .call::<_, _, ()>("ApplyMonitorsConfig", &(now.serial, TEMPORARY, logical, properties))
        .await
        .context("GNOME refused the monitor configuration")
}

/// Scales closer than this are the same one.
const SAME_SCALE: f64 = 1e-3;

impl Logical {
    fn has(&self, connector: &str) -> bool {
        self.monitors.iter().any(|(c, _)| c == connector)
    }

    /// The same monitors in the same modes, scale and rotation, wherever it is.
    fn alike(&self, other: &Logical) -> bool {
        self.monitors.len() == other.monitors.len()
            && self.monitors.iter().all(|m| other.monitors.contains(m))
            && (self.scale - other.scale).abs() < SAME_SCALE
            && self.transform == other.transform
    }
}

impl Layout {
    fn of(&self, connector: &str) -> Option<&Logical> {
        self.logical.iter().find(|l| l.has(connector))
    }

    /// The mode id of `connector`.
    pub fn mode(&self, connector: &str) -> Option<&str> {
        self.of(connector)?.monitors.iter().find(|(c, _)| c == connector).map(|(_, mode)| mode.as_str())
    }

    /// The same monitors are on, and all but `connector` as in `other`.
    fn alike_but(&self, other: &Layout, connector: &str) -> bool {
        self.logical.len() == other.logical.len()
            && self.logical.iter().all(|l| match l.has(connector) {
                true => l.monitors.len() == 1 && other.of(connector).is_some_and(|o| o.monitors.len() == 1),
                false => other.logical.iter().any(|o| o.alike(l)),
            })
    }

    /// One line, the logical monitors separated by spaces:
    /// `x,y,scale,transform,primary,CONNECTOR=MODE[,CONNECTOR=MODE...]`.
    pub fn to_line(&self) -> String {
        let logical = self.logical.iter().map(|l| {
            let mut text = format!("{},{},{},{},{}", l.x, l.y, l.scale, l.transform, u8::from(l.primary));
            for (connector, mode) in &l.monitors {
                text += &format!(",{connector}={mode}");
            }
            text
        });
        logical.collect::<Vec<_>>().join(" ")
    }

    pub fn from_line(line: &str) -> Option<Self> {
        let logical = line.split_whitespace().map(|text| {
            let mut fields = text.split(',');
            let mut next = || fields.next();
            let (x, y) = (next()?.parse().ok()?, next()?.parse().ok()?);
            let scale = next()?.parse().ok().filter(|s: &f64| s.is_finite() && *s > 0.0)?;
            let (transform, primary) = (next()?.parse().ok()?, next()? == "1");
            let monitors: Vec<(String, String)> = fields
                .map(|f| f.split_once('=').map(|(c, mode)| (c.to_string(), mode.to_string())))
                .collect::<Option<_>>()?;
            (!monitors.is_empty()).then_some(Logical { x, y, scale, transform, primary, monitors })
        });
        let logical: Vec<Logical> = logical.collect::<Option<_>>()?;
        (!logical.is_empty()).then_some(Self { logical })
    }
}

/// Left, top, width, height in the compositor's space.
type Rect = (i32, i32, i32, i32);

impl Current {
    fn monitor(&self, connector: &str) -> Option<&Monitor> {
        self.monitors.iter().find(|m| m.connector == connector)
    }

    /// Size of a logical monitor, as Mutter computes it: the pixels over the scale,
    /// rounded, swapped when rotated.
    fn size(&self, l: &Logical) -> Result<(i32, i32)> {
        let (connector, mode) = l.monitors.first().context("a logical monitor without monitors")?;
        let mode = self
            .monitor(connector)
            .and_then(|m| m.mode(mode))
            .with_context(|| format!("no mode {mode} on {connector}"))?;
        let scale = if self.physical { 1.0 } else { l.scale };
        let side = |v: u32| (f64::from(v) / scale).round() as i32;
        let (w, h) = (side(mode.width), side(mode.height));
        Ok(if l.transform % 2 == 1 { (h, w) } else { (w, h) })
    }

    fn rects(&self, layout: &Layout) -> Result<Vec<Rect>> {
        layout.logical.iter().map(|l| self.size(l).map(|(w, h)| (l.x, l.y, w, h))).collect()
    }
}

/// The layout to apply for [`set_mode`].
fn plan(base: &Layout, now: &Current, connector: &str, mode_id: &str) -> Result<Layout> {
    if now.monitor(connector).context("the screen is gone")?.mirrored {
        bail!("the screen is mirrored on another one");
    }
    if base.alike_but(&now.layout, connector) {
        if base.mode(connector) == Some(mode_id) {
            return Ok(base.clone());
        }
        let before = now.size(base.of(connector).context("the screen is gone")?)?;
        return changed(base, now, connector, mode_id, before);
    }
    // The person's scale of this monitor, the rest as it is; its size of now, for the
    // neighbours to follow the change from it.
    let mut from = now.layout.clone();
    let target = from.logical.iter_mut().find(|l| l.has(connector)).context("the screen is gone")?;
    let before = now.size(target)?;
    if let Some(own) = base.of(connector) {
        target.scale = own.scale;
    }
    changed(&from, now, connector, mode_id, before)
}

/// `from` with `connector`, `before` big until now, in mode `mode_id`, at the scale
/// the mode takes closest to the one it has. GNOME refuses overlaps and monitors that
/// touch no other one: the others keep their places when that is possible (the
/// changed one keeps one of its corners), then those right of and below it follow
/// its edges, and only then all are put in a row.
fn changed(
    from: &Layout,
    now: &Current,
    connector: &str,
    mode_id: &str,
    before: (i32, i32),
) -> Result<Layout> {
    let index = from.logical.iter().position(|l| l.has(connector)).context("the screen is gone")?;
    let mode = now
        .monitor(connector)
        .and_then(|m| m.mode(mode_id))
        .with_context(|| format!("no mode {mode_id} on {connector}"))?;
    let mut layout = from.clone();
    let target = &mut layout.logical[index];
    let (x, y, scale) = (target.x, target.y, target.scale);
    let closest = mode.scales.iter().copied().min_by(|a, b| (a - scale).abs().total_cmp(&(b - scale).abs()));
    target.scale = closest.unwrap_or(1.0);
    target.monitors = vec![(connector.to_string(), mode_id.to_string())];
    let after = now.size(target)?;
    let (dx, dy) = (before.0 - after.0, before.1 - after.1);

    for (cx, cy) in [(0, 0), (dx, 0), (0, dy), (dx, dy)] {
        let mut kept = layout.clone();
        (kept.logical[index].x, kept.logical[index].y) = (x + cx, y + cy);
        if fits(&now.rects(&kept)?) {
            return Ok(from_origin(kept));
        }
    }
    let mut followed = layout.clone();
    for (_, l) in followed.logical.iter_mut().enumerate().filter(|(i, _)| *i != index) {
        if l.x >= x + before.0 {
            l.x -= dx;
        } else if l.y >= y + before.1 {
            l.y -= dy;
        }
    }
    if fits(&now.rects(&followed)?) {
        return Ok(from_origin(followed));
    }
    in_a_row(&layout, now)
}

/// Left to right, tops aligned, in the order they have.
fn in_a_row(layout: &Layout, now: &Current) -> Result<Layout> {
    let mut order: Vec<usize> = (0..layout.logical.len()).collect();
    order.sort_by_key(|&i| (layout.logical[i].x, layout.logical[i].y));
    let mut row = layout.clone();
    let mut x = 0;
    for i in order {
        let (width, _) = now.size(&row.logical[i])?;
        (row.logical[i].x, row.logical[i].y) = (x, 0);
        x += width;
    }
    Ok(row)
}

/// Mutter wants the layout to start at 0,0.
fn from_origin(mut layout: Layout) -> Layout {
    let left = layout.logical.iter().map(|l| l.x).min().unwrap_or(0);
    let top = layout.logical.iter().map(|l| l.y).min().unwrap_or(0);
    for l in &mut layout.logical {
        (l.x, l.y) = (l.x - left, l.y - top);
    }
    layout
}

/// GNOME takes the places: none over another, and all of them joined by their edges.
fn fits(rects: &[Rect]) -> bool {
    let across = |a: &Rect, b: &Rect| a.0 < b.0 + b.2 && b.0 < a.0 + a.2;
    let down = |a: &Rect, b: &Rect| a.1 < b.1 + b.3 && b.1 < a.1 + a.3;
    let touch = |a: &Rect, b: &Rect| {
        ((a.0 + a.2 == b.0 || b.0 + b.2 == a.0) && down(a, b))
            || ((a.1 + a.3 == b.1 || b.1 + b.3 == a.1) && across(a, b))
    };
    if rects.iter().enumerate().any(|(i, a)| rects[i + 1..].iter().any(|b| across(a, b) && down(a, b))) {
        return false;
    }
    let mut joined = vec![false; rects.len()];
    let mut next = vec![0];
    while let Some(i) = next.pop() {
        if joined.get(i).is_none_or(|&seen| seen) {
            continue;
        }
        joined[i] = true;
        next.extend((0..rects.len()).filter(|&j| !joined[j] && touch(&rects[i], &rects[j])));
    }
    joined.iter().all(|&j| j)
}

/// Mode of `monitor` whose size is `width`x`height`: the mode `like` when it has
/// that size, else the refresh closest to its.
pub fn mode_like(monitor: &Monitor, like: &str, width: u32, height: u32) -> Result<String> {
    let like = monitor.mode(like);
    if let Some(mode) = like.filter(|m| (m.width, m.height) == (width, height)) {
        return Ok(mode.id.clone());
    }
    let refresh = like.map_or(60.0, |m| m.refresh);
    monitor
        .modes
        .iter()
        .filter(|m| (m.width, m.height) == (width, height))
        .min_by(|a, b| (a.refresh - refresh).abs().total_cmp(&(b.refresh - refresh).abs()))
        .map(|m| m.id.clone())
        .ok_or_else(|| anyhow!("no mode {width}x{height} on {}", monitor.connector))
}

/// Mode of `monitor` whose size is `width`x`height`, the refresh closest to the
/// current one.
pub fn mode_for(monitor: &Monitor, width: u32, height: u32) -> Result<String> {
    mode_like(monitor, &monitor.current, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [(&str, u32, u32); 5] = [
        ("3840x2160@60.000", 3840, 2160),
        ("1920x1080@60.000", 1920, 1080),
        ("1920x1080@50.000", 1920, 1080),
        ("1280x1024@60.000", 1280, 1024),
        ("1280x720@60.000", 1280, 720),
    ];
    const UHD: &str = MODES[0].0;
    const HD: &str = MODES[1].0;
    const HD_50: &str = MODES[2].0;
    const SXGA: &str = MODES[3].0;
    const SMALL: &str = MODES[4].0;

    fn at(connector: &str, x: i32, y: i32, scale: f64, mode: &str) -> Logical {
        let monitors = vec![(connector.to_string(), mode.to_string())];
        Logical { x, y, scale, transform: 0, primary: connector == "A", monitors }
    }

    fn layout(logical: &[Logical]) -> Layout {
        Layout { logical: logical.to_vec() }
    }

    /// GNOME's state with `layout`.
    fn now(layout: &Layout) -> Current {
        let modes: Vec<Mode> = MODES
            .iter()
            .map(|&(id, width, height)| Mode {
                id: id.into(),
                width,
                height,
                refresh: id.split_once('@').unwrap().1.parse().unwrap(),
                scales: if width == 1280 { vec![1.0, 1.25] } else { vec![1.0, 1.25, 1.5, 2.0] },
            })
            .collect();
        let monitors = layout.logical.iter().flat_map(|l| {
            l.monitors.iter().map(|(connector, mode)| Monitor {
                connector: connector.clone(),
                modes: modes.clone(),
                current: mode.clone(),
                x: l.x,
                y: l.y,
                scale: l.scale,
                transform: l.transform,
                primary: l.primary,
                mirrored: l.monitors.len() > 1,
            })
        });
        Current {
            serial: 1,
            monitors: monitors.collect(),
            layout: layout.clone(),
            physical: false,
            layout_mode: None,
        }
    }

    fn places(layout: &Layout) -> Vec<(i32, i32)> {
        layout.logical.iter().map(|l| (l.x, l.y)).collect()
    }

    /// Changed to `to`, then put back: the base again, exactly.
    fn there_and_back(base: &Layout, connector: &str, to: &str) -> Layout {
        let there = plan(base, &now(base), connector, to).unwrap();
        assert_eq!(there.mode(connector), Some(to));
        assert!(fits(&now(&there).rects(&there).unwrap()), "GNOME would refuse {there:?}");
        let own = base.mode(connector).unwrap();
        assert_eq!(plan(base, &now(&there), connector, own).unwrap(), *base);
        there
    }

    #[test]
    fn one_monitor_gets_its_scale_back() {
        let base = layout(&[at("A", 0, 0, 2.0, UHD)]);
        // 1280x720 takes 1.25 at most: the closest to 2.
        let there = there_and_back(&base, "A", SMALL);
        assert_eq!(there.logical[0].scale, 1.25);
        // A larger window next: from the person's 2, not from 1.25.
        assert_eq!(plan(&base, &now(&there), "A", HD).unwrap().logical[0].scale, 2.0);
    }

    #[test]
    fn side_by_side() {
        // 1920x1080 on the left, lower than the 1280x1024 on the right.
        let base = layout(&[at("A", 0, 100, 1.0, HD), at("B", 1920, 0, 1.0, SXGA)]);
        assert_eq!(places(&there_and_back(&base, "A", SMALL)), [(0, 100), (1280, 0)]);
        // The one on the right changed: nothing moves.
        assert_eq!(places(&there_and_back(&base, "B", SMALL)), [(0, 100), (1920, 0)]);
    }

    #[test]
    fn stacked_stay_stacked() {
        // Put in a row before this, and never put back.
        let base = layout(&[at("A", 0, 0, 1.5, HD), at("B", 0, 720, 1.0, SXGA)]);
        let there = there_and_back(&base, "A", SMALL);
        assert_eq!(there.logical[0].scale, 1.25);
        assert_eq!(places(&there), [(0, 0), (0, 576)]);
    }

    #[test]
    fn three_monitors() {
        let base = layout(&[at("A", 0, 0, 1.0, HD), at("B", 1920, 0, 2.0, UHD), at("C", 3840, 0, 1.0, SXGA)]);
        // B at 1280x720 and scale 1.25: 1024 wide, C follows its edge.
        assert_eq!(places(&there_and_back(&base, "B", SMALL)), [(0, 0), (1920, 0), (2944, 0)]);
        // B below A, C upright on the right of both.
        let mut base =
            layout(&[at("A", 0, 0, 1.0, HD), at("B", 0, 1080, 1.0, HD), at("C", 1920, 0, 1.0, UHD)]);
        base.logical[2].transform = 1;
        assert_eq!(places(&there_and_back(&base, "A", SMALL)), [(640, 0), (0, 1080), (1920, 0)]);
    }

    #[test]
    fn two_sessions_on_two_monitors() {
        let base = layout(&[at("A", 0, 0, 2.0, UHD), at("B", 1920, 0, 1.0, HD)]);
        let one = plan(&base, &now(&base), "A", SMALL).unwrap();
        let both = plan(&base, &now(&one), "B", SMALL).unwrap();
        assert_eq!((both.mode("A"), both.mode("B")), (Some(SMALL), Some(SMALL)));
        // The first ends: only its monitor goes back; then the other: all as before.
        let first = plan(&base, &now(&both), "A", UHD).unwrap();
        assert_eq!((first.mode("A"), first.mode("B")), (Some(UHD), Some(SMALL)));
        assert_eq!(first.logical[0].scale, 2.0);
        assert!(fits(&now(&first).rects(&first).unwrap()));
        assert_eq!(plan(&base, &now(&first), "B", HD).unwrap(), base);
    }

    #[test]
    fn monitors_that_changed_meanwhile_stay() {
        let base = layout(&[at("A", 0, 0, 1.0, HD), at("B", 1920, 0, 1.0, HD)]);
        // B was taken away.
        let alone = layout(&[at("A", 0, 0, 1.0, SMALL)]);
        let back = plan(&base, &now(&alone), "A", HD).unwrap();
        assert_eq!(back, layout(&[at("A", 0, 0, 1.0, HD)]));
        assert!(plan(&base, &now(&alone), "B", HD).is_err(), "gone");
    }

    #[test]
    fn mirrored_refused_other_mirrors_kept() {
        let mut base = layout(&[at("A", 0, 0, 1.0, HD), at("B", 1920, 0, 1.0, HD)]);
        base.logical[1].monitors.push(("C".into(), HD.into()));
        let e = plan(&base, &now(&base), "B", SMALL).unwrap_err();
        assert!(e.to_string().contains("mirrored"), "{e:#}");
        let there = there_and_back(&base, "A", SMALL);
        assert_eq!(there.logical[1].monitors, base.logical[1].monitors);
    }

    #[test]
    fn places_gnome_takes() {
        assert!(fits(&[(0, 0, 100, 100)]));
        assert!(fits(&[(0, 0, 100, 100), (100, 50, 100, 100)]));
        assert!(!fits(&[(0, 0, 100, 100), (99, 0, 100, 100)]), "one over the other");
        assert!(!fits(&[(0, 0, 100, 100), (101, 0, 100, 100)]), "apart");
        assert!(!fits(&[(0, 0, 100, 100), (100, 100, 100, 100)]), "a corner is not enough");
    }

    #[test]
    fn one_line() {
        let mut base = layout(&[
            at("A", 0, 0, 1.2468827724456787, "2560x1600@165.000+vrr"),
            at("B", 2053, -5, 1.0, "b"),
        ]);
        base.logical[1].monitors.push(("DP-1-2".into(), "c".into()));
        assert_eq!(Layout::from_line(&base.to_line()), Some(base));
        for bad in ["", "0,0,1,0,1", "0,0,0,0,1,A=b", "0,0,x,0,1,A=b", "0,0,1,0,1,A", "0,0"] {
            assert_eq!(Layout::from_line(bad), None, "{bad}");
        }
    }

    #[test]
    fn mode_of_the_same_size_kept() {
        let m = now(&layout(&[at("A", 0, 0, 1.0, HD_50)])).monitors.remove(0);
        assert_eq!(mode_for(&m, 1920, 1080).unwrap(), HD_50);
        assert_eq!(mode_like(&m, UHD, 1920, 1080).unwrap(), HD);
        assert_eq!(mode_like(&m, "gone", 1280, 720).unwrap(), SMALL);
        assert!(mode_for(&m, 1, 1).is_err());
    }
}
