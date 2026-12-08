//! Background-map legend (tegnforklaring) from WMS JSON legends (GetLegendGraphic
//! FORMAT=application/json): blank symbols dropped, pixel-identical symbols merged into one row,
//! technical rule names tidied, labels drawn with ab_glyph. Output: 1x/2x PNG + JSON for clients.

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use md5::{Digest, Md5};
use serde_json::{Value as Json, json};

use crate::image::Rgba;

/// One legend row from a WMS: label and the same symbol at DPI ×1, ×2, ×4 (None when missing).
/// `key` = `<WMS layer>/<label>`: how the curated legend manifest names a rule.
pub struct RawItem {
    pub key: String,
    pub label: String,
    pub icons: [Option<Rgba>; 3],
}

/// A merged row: cleaned labels (unique, in first-seen order), raw names, display icons ×1/×2.
pub struct Item {
    pub labels: Vec<String>,
    pub names: Vec<String>,
    pub icons: [Rgba; 2],
}

impl Item {
    pub fn label(&self) -> String {
        self.labels.join(", ")
    }
}

/// Rows of WMS JSON legend nodes (rGIS / QGIS Server): a single-symbol layer is one row titled by
/// the layer, other layers one row per symbol (untitled symbols take the layer title).
pub fn json_rows(v: &Json) -> Vec<(String, Option<Rgba>)> {
    fn icon(n: &Json) -> Option<Rgba> {
        let b = base64_decode(n.get("icon")?.as_str()?)?;
        crate::image::decode_png(&b).ok().map(|(i, _)| i)
    }
    let s = |n: &Json, k: &str| n.get(k).and_then(Json::as_str).unwrap_or("").to_string();
    let mut out = vec![];
    for n in v.get("nodes").and_then(Json::as_array).into_iter().flatten() {
        let title = s(n, "title");
        match n.get("symbols").and_then(Json::as_array) {
            Some(syms) => {
                for sy in syms {
                    let t = s(sy, "title");
                    out.push((if t.is_empty() { title.clone() } else { t }, icon(sy)));
                }
            }
            None => out.push((title, icon(n))),
        }
    }
    out
}

/// Visible extent (alpha > 8, not white) of an icon: (x0, y0, x1, y1) exclusive, None if blank.
fn ink_bbox(img: &Rgba) -> Option<(u32, u32, u32, u32)> {
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for y in 0..img.h {
        for x in 0..img.w {
            let p = &img.px[((y * img.w + x) * 4) as usize..][..4];
            if p[3] > 8 && !(p[0] > 250 && p[1] > 250 && p[2] > 250) {
                (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
            }
        }
    }
    (x1 > 0).then_some((x0, y0, x1, y1))
}

/// Centre `w`×`h` of `img` (for showing a tiny symbol from the next DPI up in the same patch).
fn centre_crop(img: &Rgba, w: u32, h: u32) -> Rgba {
    let (w, h) = (w.min(img.w), h.min(img.h));
    let (ox, oy) = ((img.w - w) / 2, (img.h - h) / 2);
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let s = (((oy + y) * img.w + ox) * 4) as usize;
        px.extend_from_slice(&img.px[s..s + (w * 4) as usize]);
    }
    Rgba { w, h, px }
}

/// A symbol this small (px at ×1) is drawn from the next DPI up so it can be seen.
const TINY: u32 = 5;

/// Display symbols ×1/×2 and the ×1 pixel hash; None when the ×1 symbol is missing or blank.
/// Tiny symbols are taken from the next DPI up, centre-cropped, so they can be seen.
fn display(icons: &[Option<Rgba>; 3]) -> Option<([Rgba; 2], [u8; 16])> {
    let [Some(i1), i2, i4] = icons else { return None };
    let (x0, y0, x1, y1) = ink_bbox(i1)?;
    let key: [u8; 16] = Md5::new().chain_update(i1.w.to_le_bytes()).chain_update(&i1.px).finalize().into();
    let tiny = x1 - x0 <= TINY && y1 - y0 <= TINY;
    let d1 = match (i2, tiny) {
        (Some(b), true) => centre_crop(b, i1.w, i1.h),
        _ => i1.clone(),
    };
    let d2 = match (i2, i4, tiny) {
        (Some(b), Some(c), true) => centre_crop(c, b.w, b.h),
        (Some(b), _, _) => b.clone(),
        (None, _, _) => upscale2(&d1),
    };
    Some(([d1, d2], key))
}

/// Blank rows out, pixel-identical ×1 symbols merged (labels joined), tiny symbols enlarged.
pub fn build(raw: Vec<RawItem>) -> Vec<Item> {
    let mut items: Vec<Item> = vec![];
    let mut by_key: std::collections::HashMap<[u8; 16], usize> = Default::default();
    for r in raw {
        let Some((icons, key)) = display(&r.icons) else { continue };
        let label = clean_label(&r.label);
        if let Some(&k) = by_key.get(&key) {
            let it = &mut items[k];
            if !label.is_empty() && !it.labels.iter().any(|l| l.eq_ignore_ascii_case(&label)) {
                it.labels.push(label);
            }
            if !it.names.contains(&r.label) {
                it.names.push(r.label);
            }
            continue;
        }
        by_key.insert(key, items.len());
        items.push(Item {
            labels: if label.is_empty() { vec![] } else { vec![label] },
            names: vec![r.label],
            icons,
        });
    }
    items
}

/// Nearest-neighbour ×2 (fallback when the ×2 DPI fetch failed).
fn upscale2(img: &Rgba) -> Rgba {
    let (w, h) = (img.w * 2, img.h * 2);
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            px.extend_from_slice(&img.px[(((y / 2) * img.w + x / 2) * 4) as usize..][..4]);
        }
    }
    Rgba { w, h, px }
}

/// Technical rule/layer name → readable text: dataset/geometry prefix (`n50_F_`, `eu_L_`,
/// `S100 P `, `j1000_P_`), scale-range tokens (`55k-12k`, `1,500k-0`), road codes (`rtt16`),
/// `Lag2`, bare numbers and `samferdsel_terreng_` dropped; CamelCase split; first letter upper.
pub fn clean_label(s: &str) -> String {
    let s = s.replace("samferdsel_terreng_", "");
    let mut toks: Vec<String> = s.split(['_', ' ']).filter(|t| !t.is_empty()).map(str::to_string).collect();
    let dataset = |t: &str| {
        let l = t.to_ascii_lowercase();
        l == "eu" || (l.len() >= 2 && matches!(l.as_bytes()[0], b'n' | b's' | b'j') && l[1..].bytes().all(|b| b.is_ascii_digit()))
    };
    if toks.len() > 2 && dataset(&toks[0]) && matches!(toks[1].as_str(), "F" | "L" | "P" | "f" | "l" | "p") {
        toks.drain(..2);
    }
    let noise = |t: &str| {
        let l = t.to_ascii_lowercase();
        let scale = l.contains('k')
            && l.split('-').all(|p| {
                let p = p.trim_end_matches('k');
                !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit() || b == b',')
            });
        let code = |pre: &str| l.strip_prefix(pre).is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()));
        scale || code("rtt") || code("lag") || l.bytes().all(|b| b.is_ascii_digit())
    };
    toks.retain(|t| !noise(t));
    let mut words = vec![];
    for t in toks {
        // CamelCase → words ("ÅpentOmråde" → "Åpent område"); all-caps tokens kept.
        let cs: Vec<char> = t.chars().collect();
        let mut w = String::new();
        for (i, &c) in cs.iter().enumerate() {
            if i > 0 && c.is_uppercase() && cs[i - 1].is_lowercase() {
                words.push(std::mem::take(&mut w));
            }
            w.push(c);
        }
        words.push(w);
    }
    let words: Vec<String> = words
        .into_iter()
        .enumerate()
        .map(|(i, w)| {
            let upper = w.chars().filter(|c| c.is_alphabetic()).all(char::is_uppercase) && w.chars().count() > 1;
            if i > 0 && !upper { w.to_lowercase() } else { w }
        })
        .collect();
    let mut out = words.join(" ");
    if let Some(c) = out.chars().next() {
        out = c.to_uppercase().chain(out.chars().skip(1)).collect();
    }
    out
}

/// Text drawing with one font at ×1 sizes scaled by `k`.
pub struct Text {
    font: FontVec,
}

impl Text {
    pub fn load(path: &std::path::Path) -> anyhow::Result<Text> {
        let b = std::fs::read(path)?;
        Ok(Text { font: FontVec::try_from_vec(b).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))? })
    }

    fn width(&self, px: f32, s: &str) -> f32 {
        let f = self.font.as_scaled(PxScale::from(px));
        let mut w = 0.0;
        let mut prev = None;
        for c in s.chars() {
            let id = f.glyph_id(c);
            if let Some(p) = prev {
                w += f.kern(p, id);
            }
            w += f.h_advance(id);
            prev = Some(id);
        }
        w
    }

    /// Greedy word wrap at `max` px; a single word longer than `max` keeps its own line.
    fn wrap(&self, px: f32, s: &str, max: f32) -> Vec<String> {
        let mut lines: Vec<String> = vec![];
        let mut cur = String::new();
        for word in s.split(' ') {
            let cand = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if !cur.is_empty() && self.width(px, &cand) > max {
                lines.push(std::mem::replace(&mut cur, word.to_string()));
            } else {
                cur = cand;
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        lines
    }

    /// Fill `s` in `rgb` with its baseline at (x, y), alpha-blended into an opaque image.
    fn draw(&self, img: &mut Rgba, px: f32, x: f32, y: f32, s: &str, rgb: [u8; 3]) {
        let f = self.font.as_scaled(PxScale::from(px));
        let mut pen = x;
        let mut prev = None;
        for c in s.chars() {
            let id = f.glyph_id(c);
            if let Some(p) = prev {
                pen += f.kern(p, id);
            }
            let g = id.with_scale_and_position(px, point(pen, y));
            pen += f.h_advance(id);
            prev = Some(id);
            let Some(og) = self.font.outline_glyph(g) else { continue };
            let b = og.px_bounds();
            og.draw(|gx, gy, cov| {
                let (ix, iy) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                if ix < 0 || iy < 0 || ix >= img.w as i32 || iy >= img.h as i32 {
                    return;
                }
                let d = &mut img.px[((iy as u32 * img.w + ix as u32) * 4) as usize..][..4];
                let a = cov.clamp(0.0, 1.0);
                for ch in 0..3 {
                    d[ch] = (rgb[ch] as f32 * a + d[ch] as f32 * (1.0 - a)).round() as u8;
                }
            });
        }
    }
}

/// Rows top to bottom on white at ×`k` (1 or 2): symbol, then its wrapped label (Noto 12 px at ×1).
pub fn render(items: &[Item], k: u32, text: Option<&Text>) -> Rgba {
    let kf = k as f32;
    let (pad, gap, px, max_w) = (2 * k, 6.0 * kf, 12.0 * kf, 280.0 * kf);
    let idx = (k as usize).min(2) - 1;
    let line_h = text.map_or(0.0, |t| {
        let f = t.font.as_scaled(PxScale::from(px));
        f.ascent() - f.descent() + f.line_gap()
    });
    let rows: Vec<(&Rgba, Vec<String>)> = items
        .iter()
        .map(|it| (&it.icons[idx], text.map(|t| t.wrap(px, &it.label(), max_w)).unwrap_or_default()))
        .collect();
    let icon_w = rows.iter().map(|(i, _)| i.w).max().unwrap_or(1);
    let text_w = text.map_or(0.0, |t| rows.iter().flat_map(|(_, ls)| ls.iter().map(|l| t.width(px, l))).fold(0.0, f32::max));
    let row_h = |(i, ls): &(&Rgba, Vec<String>)| (i.h as f32).max(ls.len() as f32 * line_h).ceil() as u32;
    let h = rows.iter().map(|r| row_h(r) + pad).sum::<u32>() + pad;
    let w = pad * 2 + icon_w + if text_w > 0.0 { (gap + text_w).ceil() as u32 } else { 0 };
    let mut out = Rgba::filled(w, h.max(1), [255, 255, 255, 255]);
    let mut y = pad;
    for r in &rows {
        let rh = row_h(r);
        let (icon, lines) = r;
        blend(&mut out, icon, pad, y + (rh - icon.h) / 2);
        if let Some(t) = text {
            let f = t.font.as_scaled(PxScale::from(px));
            // Text block centred on the row; each line's baseline at ascent within its slot.
            let top = y as f32 + (rh as f32 - lines.len() as f32 * line_h) / 2.0;
            for (n, l) in lines.iter().enumerate() {
                let base = (top + n as f32 * line_h + f.ascent()).round();
                t.draw(&mut out, px, (pad + icon_w) as f32 + gap, base, l, [0, 0, 0]);
            }
        }
        y += rh + pad;
    }
    out
}

fn blend(dst: &mut Rgba, src: &Rgba, x0: u32, y0: u32) {
    for y in 0..src.h.min(dst.h.saturating_sub(y0)) {
        for x in 0..src.w.min(dst.w.saturating_sub(x0)) {
            let s = &src.px[((y * src.w + x) * 4) as usize..][..4];
            let d = &mut dst.px[(((y0 + y) * dst.w + x0 + x) * 4) as usize..][..4];
            let a = s[3] as u32;
            for c in 0..3 {
                d[c] = ((s[c] as u32 * a + d[c] as u32 * (255 - a) + 127) / 255) as u8;
            }
        }
    }
}

/// Client form: label, raw rule names, ×2 symbol as a data URL with its ×1 (CSS px) size.
pub fn to_json(items: &[Item], scale: u32) -> anyhow::Result<Json> {
    let mut rows = vec![];
    for it in items {
        let i2 = &it.icons[1];
        let png = crate::image::encode_png_rgba(i2, crate::image::PNG_BALANCED)?;
        rows.push(json!({
            "label": it.label(),
            "names": it.names,
            "icon": format!("data:image/png;base64,{}", base64_encode(&png)),
            "width": it.icons[0].w,
            "height": it.icons[0].h,
        }));
    }
    Ok(json!({"scale": scale, "items": rows}))
}

// ── curated legend (manifest: RMAPPROXY_LEGEND_MANIFEST) ─────────────────────────────────────
// Rows, names, groups and regions come from the file; symbols from the WMS. A row shows the
// symbols of those of its rules that render at the scale (identical ones once).

/// A region or group: id with Norwegian and English names.
pub struct Named {
    pub id: String,
    pub nb: String,
    pub en: String,
}

/// One curated row: names and the rule keys (`<WMS layer>/<label>`) whose symbols it shows.
pub struct Entry {
    pub nb: String,
    pub en: String,
    pub rules: Vec<String>,
}

/// Group id → its rows, in file order.
pub type Sections = Vec<(String, Vec<Entry>)>;

pub struct Manifest {
    pub regions: Vec<Named>,
    pub groups: Vec<Named>,
    /// region id → sections, in file order.
    pub legends: Vec<(String, Sections)>,
    pub ignore: std::collections::HashSet<String>,
}

type Yaml = serde_yaml::Value;

fn ystr(v: &Yaml, k: &str) -> String {
    v.get(k).and_then(Yaml::as_str).unwrap_or("").to_string()
}

/// Mapping entries in file order (serde_yaml keeps it); null = empty.
fn ymap(v: Option<&Yaml>, what: &str) -> anyhow::Result<Vec<(String, Yaml)>> {
    match v {
        None | Some(Yaml::Null) => Ok(vec![]),
        Some(Yaml::Mapping(m)) => m
            .iter()
            .map(|(k, v)| Ok((k.as_str().ok_or_else(|| anyhow::anyhow!("{what}: key {k:?} not a string"))?.to_string(), v.clone())))
            .collect(),
        Some(_) => anyhow::bail!("{what}: not a mapping"),
    }
}

fn ystrs(v: Option<&Yaml>) -> Vec<String> {
    v.and_then(Yaml::as_sequence).map(|s| s.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

impl Manifest {
    /// Parse and check: every region/group used under `legends` is declared, every row has `nb`.
    pub fn parse(s: &str) -> anyhow::Result<Manifest> {
        let doc: Yaml = serde_yaml::from_str(s)?;
        let named = |what: &str| -> anyhow::Result<Vec<Named>> {
            Ok(ymap(doc.get(what), what)?.into_iter().map(|(id, v)| Named { nb: ystr(&v, "nb"), en: ystr(&v, "en"), id }).collect())
        };
        let (regions, groups) = (named("regions")?, named("groups")?);
        let mut legends = vec![];
        for (r, gs) in ymap(doc.get("legends"), "legends")? {
            anyhow::ensure!(regions.iter().any(|x| x.id == r), "legends.{r}: region not declared under regions");
            let mut sections = vec![];
            for (g, es) in ymap(Some(&gs), &format!("legends.{r}"))? {
                anyhow::ensure!(groups.iter().any(|x| x.id == g), "legends.{r}.{g}: group not declared under groups");
                let mut rows = vec![];
                for e in es.as_sequence().map(Vec::as_slice).unwrap_or_default() {
                    let nb = ystr(e, "nb");
                    anyhow::ensure!(!nb.is_empty(), "legends.{r}.{g}: row without nb");
                    rows.push(Entry { nb, en: ystr(e, "en"), rules: ystrs(e.get("rules")) });
                }
                sections.push((g, rows));
            }
            legends.push((r, sections));
        }
        Ok(Manifest { regions, groups, legends, ignore: ystrs(doc.get("ignore")).into_iter().collect() })
    }
}

/// A rendered symbol of one rule key.
pub struct Sym {
    pub icons: [Rgba; 2],
    hash: [u8; 16],
}

/// Non-blank display symbols per rule key (a key can carry several rules with the same label).
pub fn symbols(raw: &[RawItem]) -> std::collections::HashMap<String, Vec<Sym>> {
    let mut m: std::collections::HashMap<String, Vec<Sym>> = Default::default();
    for r in raw {
        if let Some((icons, hash)) = display(&r.icons) {
            let v = m.entry(r.key.clone()).or_default();
            if !v.iter().any(|s| s.hash == hash) {
                v.push(Sym { icons, hash });
            }
        }
    }
    m
}

pub struct Row<'m> {
    pub entry: &'m Entry,
    pub keys: Vec<&'m str>,
    pub icons: Vec<&'m [Rgba; 2]>,
}

pub struct Section<'m> {
    pub group: &'m Named,
    pub rows: Vec<Row<'m>>,
}

pub struct Curated<'m> {
    pub region: &'m Named,
    pub sections: Vec<Section<'m>>,
}

/// One legend per region (all declared regions, also empty ones, so clients never 404), plus the
/// rule keys that render here but are in neither `rules` nor `ignore` (drift: a new style rule).
pub fn curate<'m>(m: &'m Manifest, syms: &'m std::collections::HashMap<String, Vec<Sym>>) -> (Vec<Curated<'m>>, Vec<String>) {
    let mut listed: std::collections::HashSet<&str> = m.ignore.iter().map(String::as_str).collect();
    let mut out = vec![];
    for region in &m.regions {
        let mut sections = vec![];
        for (g, rows) in m.legends.iter().filter(|(r, _)| *r == region.id).flat_map(|(_, s)| s) {
            let group = m.groups.iter().find(|x| x.id == *g).expect("checked in parse");
            let mut sec = Section { group, rows: vec![] };
            for e in rows {
                let mut row = Row { entry: e, keys: vec![], icons: vec![] };
                let mut seen: Vec<[u8; 16]> = vec![];
                for k in &e.rules {
                    listed.insert(k);
                    for s in syms.get(k).into_iter().flatten() {
                        if !row.keys.contains(&k.as_str()) {
                            row.keys.push(k);
                        }
                        if !seen.contains(&s.hash) {
                            seen.push(s.hash);
                            row.icons.push(&s.icons);
                        }
                    }
                }
                if !row.icons.is_empty() {
                    sec.rows.push(row);
                }
            }
            if !sec.rows.is_empty() {
                sections.push(sec);
            }
        }
        out.push(Curated { region, sections });
    }
    let mut unmapped: Vec<String> = syms.keys().filter(|k| !listed.contains(k.as_str())).cloned().collect();
    unmapped.sort();
    (out, unmapped)
}

/// Curated legend at ×`k`: group heading with a rule under it, then rows of symbols side by side
/// and the wrapped Norwegian name (Noto 12 px, headings 14 px at ×1).
pub fn render_curated(c: &Curated, k: u32, text: Option<&Text>) -> Rgba {
    let kf = k as f32;
    let (pad, sgap, gap, px, hpx, max_w) = (2 * k, 3 * k, 6.0 * kf, 12.0 * kf, 14.0 * kf, 280.0 * kf);
    let idx = (k as usize).min(2) - 1;
    let lh = |p: f32| {
        text.map_or(0.0, |t| {
            let f = t.font.as_scaled(PxScale::from(p));
            f.ascent() - f.descent() + f.line_gap()
        })
    };
    let (line_h, head_h) = (lh(px), lh(hpx));
    let icons_w = |r: &Row| r.icons.iter().map(|i| i[idx].w).sum::<u32>() + sgap * r.icons.len().saturating_sub(1) as u32;
    let icon_w = c.sections.iter().flat_map(|s| &s.rows).map(icons_w).max().unwrap_or(1);
    let wrapped: Vec<Vec<Vec<String>>> =
        c.sections.iter().map(|s| s.rows.iter().map(|r| text.map(|t| t.wrap(px, &r.entry.nb, max_w)).unwrap_or_default()).collect()).collect();
    let text_w = text.map_or(0.0, |t| {
        let rows = wrapped.iter().flatten().flatten().map(|l| t.width(px, l));
        let heads = c.sections.iter().map(|s| t.width(hpx, &s.group.nb));
        rows.chain(heads).fold(0.0, f32::max)
    });
    let row_h = |r: &Row, ls: &Vec<String>| {
        let ih = r.icons.iter().map(|i| i[idx].h).max().unwrap_or(0) as f32;
        ih.max(ls.len() as f32 * line_h).ceil() as u32
    };
    let head_block = |first: bool| if text.is_some() { (if first { 0 } else { 8 * k }) + head_h.ceil() as u32 + 3 * k + k } else { 0 };
    let mut h = pad;
    for (si, s) in c.sections.iter().enumerate() {
        h += head_block(si == 0) + pad;
        h += s.rows.iter().zip(&wrapped[si]).map(|(r, ls)| row_h(r, ls) + pad).sum::<u32>();
    }
    let w = (pad * 2 + icon_w + if text_w > 0.0 { (gap + text_w).ceil() as u32 } else { 0 }).max(1);
    let mut out = Rgba::filled(w, h.max(1), [255, 255, 255, 255]);
    let mut y = pad;
    for (si, s) in c.sections.iter().enumerate() {
        if let Some(t) = text {
            y += if si == 0 { 0 } else { 8 * k };
            let f = t.font.as_scaled(PxScale::from(hpx));
            t.draw(&mut out, hpx, pad as f32, (y as f32 + f.ascent()).round(), &s.group.nb, [0, 0, 0]);
            y += head_h.ceil() as u32 + 3 * k;
            for yy in y..(y + k).min(out.h) {
                for x in pad..w - pad {
                    out.px[((yy * w + x) * 4) as usize..][..3].copy_from_slice(&[0, 0, 0]);
                }
            }
            y += k;
        }
        y += pad;
        for (r, lines) in s.rows.iter().zip(&wrapped[si]) {
            let rh = row_h(r, lines);
            let mut x = pad;
            for i in &r.icons {
                let i = &i[idx];
                blend(&mut out, i, x, y + (rh - i.h) / 2);
                x += i.w + sgap;
            }
            if let Some(t) = text {
                let f = t.font.as_scaled(PxScale::from(px));
                let top = y as f32 + (rh as f32 - lines.len() as f32 * line_h) / 2.0;
                for (n, l) in lines.iter().enumerate() {
                    t.draw(&mut out, px, (pad + icon_w) as f32 + gap, (top + n as f32 * line_h + f.ascent()).round(), l, [0, 0, 0]);
                }
            }
            y += rh + pad;
        }
    }
    out
}

/// Client form of a curated legend: groups → rows (nb/en, rule keys, ×2 symbols as data URLs
/// with their ×1 CSS size).
pub fn to_json_curated(c: &Curated, scale: u32) -> anyhow::Result<Json> {
    let mut groups = vec![];
    for s in &c.sections {
        let mut items = vec![];
        for r in &s.rows {
            let mut icons = vec![];
            for i in &r.icons {
                let png = crate::image::encode_png_rgba(&i[1], crate::image::PNG_BALANCED)?;
                icons.push(json!({"icon": format!("data:image/png;base64,{}", base64_encode(&png)), "width": i[0].w, "height": i[0].h}));
            }
            items.push(json!({"label": r.entry.nb, "en": r.entry.en, "keys": r.keys, "icons": icons}));
        }
        groups.push(json!({"id": s.group.id, "nb": s.group.nb, "en": s.group.en, "items": items}));
    }
    Ok(json!({
        "scale": scale,
        "region": {"id": c.region.id, "nb": c.region.nb, "en": c.region.en},
        "groups": groups,
    }))
}

const B64: &[u8; 64] =b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() { B64[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for b in s.bytes().filter(|b| !b.is_ascii_whitespace() && *b != b'=') {
        acc = acc << 6 | B64.iter().position(|&c| c == b)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_technical_names() {
        for (a, b) in [
            ("n50_L_samferdsel_terreng_motorveg", "Motorveg"),
            ("eu_L_roadl_rtt16_motorway_tunnel_1000k-12k", "Roadl motorway tunnel"),
            ("n50_F_ÅpentOmråde", "Åpent område"),
            ("n50_F_SportIdrettPlass", "Sport idrett plass"),
            ("eu_P_builtupp_4_1,500k-0", "Builtupp"),
            ("S100 F morene", "Morene"),
            ("s100_L_veg_Lag2", "Veg"),
            ("j1000_P_lufthavn", "Lufthavn"),
            ("n50_L_ElvBekk_2", "Elv bekk"),
            ("Sykehus m akuttmottak 105k-3k", "Sykehus m akuttmottak"),
            ("Maritime grenser — avtaltavgrensningslinje", "Maritime grenser — avtaltavgrensningslinje"),
            ("Hav", "Hav"),
            ("n50_P_MastTele", "Mast tele"),
        ] {
            assert_eq!(clean_label(a), b, "{a}");
        }
    }

    const MANIFEST: &str = r#"
version: 1
regions:
  main: {nb: "Hovedland", en: "Mainland"}
  islands: {nb: "Øyer", en: "Islands"}
groups:
  vann: {nb: "Vann og hav", en: "Water"}
  arealdekke: {nb: "Arealdekke", en: "Land cover"}
legends:
  main:
    vann:
      - nb: "Innsjø"
        en: "Lake"
        rules:
          - "lakes/lake_detail"
          - "lakes/lake_medium"
          - "lakes/lake_small"
      - nb: "Hav"
        rules: ["sea/Sea"]
    arealdekke:
      - nb: "Skog"
        rules: ["landcover/forest"]
ignore:
  - "mask/glacier_mask"
"#;

    /// Opaque `w`×`h` symbol of one colour (distinct colours = distinct symbols).
    fn sym(c: u8) -> [Option<Rgba>; 3] {
        let i = |k: u32| Some(Rgba::filled(26 * k, 15 * k, [c, 40, 200, 255]));
        [i(1), i(2), i(4)]
    }

    fn raw(key: &str, c: u8) -> RawItem {
        RawItem { key: key.into(), label: key.split('/').nth(1).unwrap().into(), icons: sym(c) }
    }

    #[test]
    fn manifest_parses_in_order_and_checks_ids() {
        let m = Manifest::parse(MANIFEST).unwrap();
        assert_eq!(m.regions.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["main", "islands"]);
        let (r, secs) = &m.legends[0];
        assert_eq!(r, "main");
        assert_eq!(secs.iter().map(|(g, _)| g.as_str()).collect::<Vec<_>>(), ["vann", "arealdekke"]);
        assert_eq!(secs[0].1[0].rules.len(), 3);
        assert_eq!(secs[0].1[1].en, "");
        assert!(m.ignore.contains("mask/glacier_mask"));
        let bad = MANIFEST.replace("    arealdekke:\n", "    skog:\n");
        assert!(Manifest::parse(&bad).err().unwrap().to_string().contains("group not declared"));
        let bad = MANIFEST.replace("  main:\n    vann:", "  elsewhere:\n    vann:");
        assert!(Manifest::parse(&bad).err().unwrap().to_string().contains("region not declared"));
    }

    #[test]
    fn curate_rows_per_region_with_drift() {
        let m = Manifest::parse(MANIFEST).unwrap();
        let blank = RawItem { key: "sea/Sea".into(), label: "Sea".into(), icons: [Some(Rgba::filled(26, 15, [0, 0, 0, 0])), None, None] };
        let raws = vec![
            raw("lakes/lake_medium", 10),
            raw("lakes/lake_small", 10), // same symbol as lake_medium → shown once
            raw("lakes/lake_detail", 20),  // other symbol → side by side
            blank,                          // Sea blank here → row dropped
            raw("landcover/forest", 30),
            raw("mask/glacier_mask", 40), // ignored
            raw("tunnels/footway_tunnel", 50), // new rule → drift
        ];
        let syms = symbols(&raws);
        let (legends, drift) = curate(&m, &syms);
        assert_eq!(drift, ["tunnels/footway_tunnel"]);
        assert_eq!(legends.len(), 2, "every region, also empty ones");
        let no = &legends[0];
        assert_eq!(no.region.id, "main");
        assert_eq!(no.sections.len(), 2);
        let innsjo = &no.sections[0].rows[0];
        assert_eq!(innsjo.entry.nb, "Innsjø");
        assert_eq!(innsjo.icons.len(), 2);
        assert_eq!(innsjo.keys, ["lakes/lake_detail", "lakes/lake_medium", "lakes/lake_small"]);
        assert_eq!(no.sections[0].rows.len(), 1, "blank Sea dropped");
        assert!(legends[1].sections.is_empty());
        // Without a font: symbols only, two side by side in the widest row.
        let img = render_curated(no, 1, None);
        assert_eq!(img.w, 2 * 2 + 26 * 2 + 3);
        assert_eq!(render_curated(no, 2, None).w, 2 * 4 + 52 * 2 + 6);
        let j = to_json_curated(no, 25000).unwrap();
        assert_eq!(j["region"]["id"], "main");
        assert_eq!(j["groups"][0]["nb"], "Vann og hav");
        assert_eq!(j["groups"][0]["items"][0]["en"], "Lake");
        assert_eq!(j["groups"][0]["items"][0]["icons"].as_array().unwrap().len(), 2);
        assert_eq!(j["groups"][0]["items"][0]["icons"][0]["width"], 26);
        assert_eq!(render_curated(&legends[1], 1, None).h, 2, "empty region renders a stub");
    }

    #[test]
    fn drops_blank_merges_identical_enlarges_tiny() {
        let dot = |w: u32, h: u32, r: u32| {
            let mut i = Rgba::filled(w, h, [0, 0, 0, 0]);
            for y in h / 2 - r..h / 2 + r {
                for x in w / 2 - r..w / 2 + r {
                    i.px[((y * w + x) * 4) as usize..][..4].copy_from_slice(&[200, 0, 0, 255]);
                }
            }
            i
        };
        let blank = Rgba::filled(26, 15, [0, 0, 0, 0]);
        let raw = vec![
            RawItem { key: String::new(), label: "n50_P_tank".into(), icons: [Some(dot(26, 15, 1)), Some(dot(52, 30, 2)), Some(dot(104, 60, 4))] },
            RawItem { key: String::new(), label: "Eu P gnamep".into(), icons: [Some(blank), None, None] },
            RawItem { key: String::new(), label: "n50_P_bolig".into(), icons: [Some(dot(26, 15, 1)), Some(dot(52, 30, 2)), Some(dot(104, 60, 4))] },
            RawItem { key: String::new(), label: "s100_P_tank".into(), icons: [Some(dot(26, 15, 1)), None, None] },
        ];
        let items = build(raw);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label(), "Tank, Bolig");
        assert_eq!(items[0].names.len(), 3);
        // Tiny 2×2 dot shown from the ×2 fetch: 4×4 in the ×1 patch, 8×8 in ×2.
        assert_eq!(ink_bbox(&items[0].icons[0]).map(|(a, b, c, d)| (c - a, d - b)), Some((4, 4)));
        assert_eq!(ink_bbox(&items[0].icons[1]).map(|(a, b, c, d)| (c - a, d - b)), Some((8, 8)));
        assert_eq!((items[0].icons[0].w, items[0].icons[1].w), (26, 52));
    }

    #[test]
    fn base64_roundtrip() {
        for d in [&b""[..], b"a", b"ab", b"abc", b"\x00\xff\x10legend"] {
            assert_eq!(base64_decode(&base64_encode(d)).unwrap(), d);
        }
    }

    #[test]
    fn json_rows_flatten_nodes() {
        let v = json!({"nodes": [
            {"type": "layer", "title": "Hav", "icon": "x"},
            {"type": "layer", "title": "Veg", "symbols": [{"title": "", "icon": "x"}, {"title": "Sti", "icon": "x"}]},
        ]});
        let labels: Vec<String> = json_rows(&v).into_iter().map(|(l, _)| l).collect();
        assert_eq!(labels, ["Hav", "Veg", "Sti"]);
    }

    /// Real legends from a running rGIS: LEGEND_E2E_BASE (`http://localhost:18000/?MAP=/p/`),
    /// LEGEND_E2E_PROJECTS (comma list, layer = project name), LEGEND_E2E_SCALE, LEGEND_E2E_OUT,
    /// RMAPPROXY_LEGEND_FONT. `cargo test legend_e2e -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn legend_e2e() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k}"));
        let (base, out) = (env("LEGEND_E2E_BASE"), std::path::PathBuf::from(env("LEGEND_E2E_OUT")));
        let scale: u32 = env("LEGEND_E2E_SCALE").parse().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut raw = vec![];
        for p in env("LEGEND_E2E_PROJECTS").split(',') {
            let get = |k: u32| {
                let u = format!(
                    "{base}{p}.qgs&SERVICE=WMS&REQUEST=GetLegendGraphic&VERSION=1.3.0&FORMAT=application%2Fjson&LAYERTITLE=false&DPI={}&LAYER={p}&SCALE={scale}",
                    96 * k
                );
                rt.block_on(async { reqwest::get(&u).await.ok()?.bytes().await.ok() })
                    .and_then(|b| serde_json::from_slice::<Json>(&b).ok())
                    .map(|v| json_rows(&v))
            };
            let (r1, r2, r4) = (get(1), get(2), get(4));
            let Some(r1) = r1 else { eprintln!("{p}: no legend"); continue };
            let pick = |r: &Option<Vec<(String, Option<Rgba>)>>, i: usize| r.as_ref().filter(|r| r.len() == r1.len()).and_then(|r| r[i].1.clone());
            for (i, (l, ic)) in r1.iter().enumerate() {
                raw.push(RawItem { key: format!("{p}/{l}"), label: l.clone(), icons: [ic.clone(), pick(&r2, i), pick(&r4, i)] });
            }
        }
        let n_raw = raw.len();
        let text = Text::load(std::path::Path::new(&env("RMAPPROXY_LEGEND_FONT"))).unwrap();
        // Optional LEGEND_E2E_MANIFEST (legend manifest YAML): curated per-region legends too.
        if let Ok(path) = std::env::var("LEGEND_E2E_MANIFEST") {
            let m = Manifest::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let syms = symbols(&raw);
            let (legends, drift) = curate(&m, &syms);
            eprintln!("{} keys with symbols, {} not in manifest: {drift:?}", syms.len(), drift.len());
            for c in &legends {
                let rows: usize = c.sections.iter().map(|s| s.rows.len()).sum();
                let base = format!("topo-{}-{scale}", c.region.id);
                for (k, f) in [(1, format!("{base}.png")), (2, format!("{base}@2x.png"))] {
                    let img = render_curated(c, k, Some(&text));
                    std::fs::write(out.join(&f), crate::image::encode_png_rgba(&img, crate::image::PNG_BALANCED).unwrap()).unwrap();
                    eprintln!("{f}: {rows} rows, {}x{}", img.w, img.h);
                }
                std::fs::write(out.join(format!("{base}.json")), serde_json::to_vec_pretty(&to_json_curated(c, scale).unwrap()).unwrap()).unwrap();
            }
        }
        let items = build(raw);
        eprintln!("raw rows {n_raw} → legend rows {}", items.len());
        for (k, f) in [(1, format!("topo-{scale}.png")), (2, format!("topo-{scale}@2x.png"))] {
            let img = render(&items, k, Some(&text));
            eprintln!("{f}: {}x{}", img.w, img.h);
            std::fs::write(out.join(f), crate::image::encode_png_rgba(&img, crate::image::PNG_BALANCED).unwrap()).unwrap();
        }
        std::fs::write(out.join(format!("topo-{scale}.json")), serde_json::to_vec_pretty(&to_json(&items, scale).unwrap()).unwrap()).unwrap();
    }
}
