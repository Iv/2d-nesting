//! Row layout for elongated parts (panels), without the solver: parts are lined up in rows along
//! the sheet, each slid against the previous one (turned 0° or 180°, whichever ends the row
//! sooner, so slanted ends interlock), and the rows are stacked on sheets with the fullest rows at
//! the bottom. A sheet so made has its long parts in tight rows and its short parts at the ends of
//! rows or in a row of their own along the top, never as islands between rows. Many orders are
//! tried; the one with the fewest sheets and least fabric wins.

use crate::compact::{self, free_run, Axis};
use crate::geom::{BBox, Demand, Placement, Pt, Ring, Sheet, Transform};
use crate::solver::{Budget, NestParams};
use anyhow::{bail, Result};
use rand::rngs::Xoshiro256PlusPlus;
use rand::{RngExt, SeedableRng};
use std::time::Instant;

/// Random spread of the part order around longest-first, as a fraction of the length.
const JITTER: f64 = 0.25;

struct Row {
    placements: Vec<Placement>,
    rings: Vec<Ring>,
    len: f64,
    height: f64,
    area: f64,
}

/// Lays out `counts[i]` copies of each part in rows on sheets. `budget` bounds the number of
/// orders tried (by time, or one per iteration); the first order is longest-first.
pub fn make_sheets(demands: &[Demand], counts: &[usize], params: &NestParams, budget: Budget, seed: u64) -> Result<Vec<Sheet>> {
    for (i, d) in demands.iter().enumerate() {
        let b = d.part.shape.bbox();
        if counts[i] > 0 && (b.width() > params.length + 1e-6 || b.height() > params.width + 1e-6) {
            bail!(
                "{}: {:.0} x {:.0} mm does not fit a {} x {} mm sheet lying along it; rows keep parts at 0° or 180°, use another --strategy",
                d.part.name,
                b.width(),
                b.height(),
                params.length,
                params.width
            );
        }
    }
    let copies: Vec<usize> = counts.iter().enumerate().flat_map(|(i, &c)| std::iter::repeat_n(i, c)).collect();
    if copies.is_empty() {
        return Ok(Vec::new());
    }
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(seed);
    let started = Instant::now();
    let mut best: Option<((usize, f64), Vec<Sheet>)> = None;
    for k in 0.. {
        let done = match budget {
            Budget::Time(t) => k > 0 && started.elapsed() >= t,
            Budget::Iterations(n) => k >= n.max(1),
        };
        if done {
            break;
        }
        let jitter = if k == 0 { 0.0 } else { JITTER };
        let mut keyed: Vec<(f64, usize)> = copies
            .iter()
            .map(|&i| (demands[i].part.shape.bbox().width() * (1.0 + jitter * (2.0 * rng.random::<f64>() - 1.0)), i))
            .collect();
        keyed.sort_by(|a, b| b.0.total_cmp(&a.0));
        let sheets = lay_out(demands, &keyed.iter().map(|&(_, i)| i).collect::<Vec<_>>(), params);
        let len = |s: &Sheet| s.used_length;
        let score = (sheets.len(), sheets.iter().map(|s| params.consumed(demands, &s.placements, len(s))).sum::<f64>());
        if best.as_ref().is_none_or(|b| score.0 < b.0.0 || (score.0 == b.0.0 && score.1 < b.0.1 - 1e-6)) {
            best = Some((score, sheets));
        }
    }
    Ok(best.expect("at least one order").1)
}

/// One layout: rows first-fit in the given order, then rows first-fit by height onto sheets. A
/// sheet with spare width (the last one, typically) is laid out again in shorter rows stacked up.
fn lay_out(demands: &[Demand], order: &[usize], params: &NestParams) -> Vec<Sheet> {
    let mut sheets = stack(demands, &build_rows(demands, order, params, params.length), params);
    for sheet in sheets.iter_mut() {
        let parts: Vec<usize> = order.iter().copied().filter(|i| sheet.placements.iter().any(|p| p.part == *i)).collect();
        let mut own: Vec<usize> = Vec::new();
        for i in parts {
            if !own.contains(&i) {
                let n = sheet.placements.iter().filter(|p| p.part == i).count();
                own.extend(std::iter::repeat_n(i, n));
            }
        }
        own.sort_by_key(|&i| order.iter().position(|&o| o == i));
        // Shortest row length at which the sheet's parts still go on one sheet.
        let longest = own.iter().map(|&i| demands[i].part.shape.bbox().width()).fold(0.0, f64::max);
        let (mut lo, mut hi) = (longest, sheet.used_length);
        let mut best: Option<Sheet> = None;
        for _ in 0..12 {
            if hi - lo < 20.0 {
                break;
            }
            let mid = (lo + hi) / 2.0;
            let try_sheets = stack(demands, &build_rows(demands, &own, params, mid), params);
            if try_sheets.len() == 1 {
                hi = mid;
                best = try_sheets.into_iter().next();
            } else {
                lo = mid;
            }
        }
        if let Some(b) = best
            && b.used_length < sheet.used_length - 1.0
        {
            *sheet = b;
        }
    }
    sheets.sort_by(|a, b| b.used_length.total_cmp(&a.used_length));
    sheets
}

/// Rows of at most `cap` mm, parts first-fit in the given order.
fn build_rows(demands: &[Demand], order: &[usize], params: &NestParams, cap: f64) -> Vec<Row> {
    let (l, g) = (cap, params.gap);
    let mut rows: Vec<Row> = Vec::new();
    for &part in order {
        let shape = &demands[part].part.shape;
        let mut placed = false;
        for row in rows.iter_mut() {
            if row.len + g + 0.5 * shape.bbox().width() > l {
                continue;
            }
            // The turn that ends the row sooner.
            let fit = [0.0, 180.0]
                .into_iter()
                .filter_map(|rot| append(demands, row, part, rot, g))
                .filter(|(_, r)| BBox::of(r.iter().copied()).max.x <= l + 1e-6)
                .min_by(|a, b| BBox::of(a.1.iter().copied()).max.x.total_cmp(&BBox::of(b.1.iter().copied()).max.x));
            if let Some((p, r)) = fit {
                push(row, p, r, shape.area());
                placed = true;
                break;
            }
        }
        if !placed {
            let mut row = Row { placements: Vec::new(), rings: Vec::new(), len: 0.0, height: 0.0, area: 0.0 };
            let (p, r) = append(demands, &row, part, 0.0, g).expect("an empty row takes any part");
            push(&mut row, p, r, shape.area());
            rows.push(row);
        }
    }
    rows
}

/// Rows onto sheets, tallest first; on each sheet the fullest rows go to the bottom.
fn stack(demands: &[Demand], rows: &[Row], params: &NestParams) -> Vec<Sheet> {
    let (l, w, g) = (params.length, params.width, params.gap);
    let mut by_height: Vec<usize> = (0..rows.len()).collect();
    by_height.sort_by(|&a, &b| rows[b].height.total_cmp(&rows[a].height));
    let mut bins: Vec<(f64, Vec<usize>)> = Vec::new();
    for r in by_height {
        let h = rows[r].height;
        match bins.iter_mut().find(|(used, _)| used + g + h <= w + 1e-6) {
            Some(bin) => {
                bin.0 += g + h;
                bin.1.push(r);
            }
            None => bins.push((h, vec![r])),
        }
    }
    let mut sheets = Vec::new();
    for (_, mut members) in bins {
        let fill = |r: usize| rows[r].area / (l * rows[r].height.max(1.0));
        members.sort_by(|&a, &b| fill(b).total_cmp(&fill(a)));
        let mut placements = Vec::new();
        let mut y = 0.0;
        for r in members {
            for p in &rows[r].placements {
                let mut p = p.clone();
                p.transform.translation.y += y;
                placements.push(p);
            }
            y += rows[r].height + g;
        }
        compact::slide(demands, &mut placements, g);
        let used_length = placements
            .iter()
            .map(|p| demands[p.part].part.shape.transformed(&p.transform).bbox().max.x)
            .fold(0.0, f64::max);
        sheets.push(Sheet { width: w, length: l, used_length, placements });
    }
    sheets
}

/// The part turned by `rot`, bottom at y = 0, put after the row's end and slid back against it.
fn append(demands: &[Demand], row: &Row, part: usize, rot: f64, gap: f64) -> Option<(Placement, Ring)> {
    let turned = demands[part].part.shape.transformed(&Transform { rotation_deg: rot, translation: Pt::new(0.0, 0.0) });
    let b = turned.bbox();
    let x0 = if row.rings.is_empty() { 0.0 } else { row.len + gap + 1.0 };
    let t = Pt::new(x0 - b.min.x, -b.min.y);
    let ring: Ring = turned.outer.iter().map(|p| Pt::new(p.x + t.x, p.y + t.y)).collect();
    let mut rings = row.rings.clone();
    rings.push(ring);
    let s = if row.rings.is_empty() { 0.0 } else { free_run(&rings, rings.len() - 1, Axis::X, gap) };
    let ring: Ring = rings.pop()?.into_iter().map(|p| Pt::new(p.x - s, p.y)).collect();
    Some((Placement { part, transform: Transform { rotation_deg: rot, translation: Pt::new(t.x - s, t.y) } }, ring))
}

fn push(row: &mut Row, p: Placement, ring: Ring, area: f64) {
    let b = BBox::of(ring.iter().copied());
    row.len = row.len.max(b.max.x);
    row.height = row.height.max(b.max.y);
    row.area += area;
    row.placements.push(p);
    row.rings.push(ring);
}
