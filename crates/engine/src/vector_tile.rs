//! Reader for Mapbox vector tiles, as far as drawing a map needs.

use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct VectorTile {
    pub layers: Vec<Layer>,
}

#[derive(Debug, Default)]
pub struct Layer {
    pub name: String,
    pub extent: f32,
    pub features: Vec<Feature>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Point,
    Line,
    Area,
}

#[derive(Debug)]
pub struct Feature {
    pub shape: Shape,
    /// Text and whole-number properties; the rest is not used.
    pub tags: HashMap<String, String>,
    /// One path per line or ring, in tile units.
    pub paths: Vec<Vec<[f32; 2]>>,
}

impl Feature {
    pub fn tag(&self, key: &str) -> &str {
        self.tags.get(key).map_or("", String::as_str)
    }

    pub fn number(&self, key: &str) -> f32 {
        self.tag(key).parse().unwrap_or(0.0)
    }
}

/// Protocol-buffer fields. Ends at the first thing it cannot read.
struct Fields<'a>(&'a [u8]);

enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

fn varint(b: &mut &[u8]) -> Option<u64> {
    let mut out = 0u64;
    for shift in (0..64).step_by(7) {
        let (&first, rest) = b.split_first()?;
        *b = rest;
        out |= u64::from(first & 0x7f) << shift;
        if first < 0x80 {
            return Some(out);
        }
    }
    None
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, tail) = b.split_at_checked(n)?;
    *b = tail;
    Some(head)
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, Value<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let key = varint(&mut self.0)?;
        let value = match key & 7 {
            0 => Value::Number(varint(&mut self.0)?),
            1 => Value::Bytes(take(&mut self.0, 8)?),
            2 => {
                let n = usize::try_from(varint(&mut self.0)?).ok()?;
                Value::Bytes(take(&mut self.0, n)?)
            }
            5 => Value::Bytes(take(&mut self.0, 4)?),
            _ => return None,
        };
        Some((key >> 3, value))
    }
}

fn numbers(mut b: &[u8]) -> impl Iterator<Item = u64> {
    std::iter::from_fn(move || if b.is_empty() { None } else { varint(&mut b) })
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn zigzag(v: u64) -> i64 {
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

fn paths(commands: &[u8]) -> Vec<Vec<[f32; 2]>> {
    let mut out: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut it = numbers(commands);
    let (mut x, mut y) = (0i64, 0i64);
    while let Some(c) = it.next() {
        let (what, count) = (c & 7, c >> 3);
        if what == 7 {
            continue; // rings are closed when drawn
        }
        for _ in 0..count {
            let (Some(dx), Some(dy)) = (it.next(), it.next()) else { return out };
            (x, y) = (x.wrapping_add(zigzag(dx)), y.wrapping_add(zigzag(dy)));
            let p = [x as f32, y as f32];
            match out.last_mut() {
                Some(path) if what == 2 => path.push(p),
                _ => out.push(vec![p]),
            }
        }
    }
    out
}

fn layer(b: &[u8]) -> Layer {
    let mut out = Layer { extent: 4096.0, ..Layer::default() };
    let (mut keys, mut values, mut raw) = (Vec::new(), Vec::new(), Vec::new());
    for (field, v) in Fields(b) {
        match (field, v) {
            (1, Value::Bytes(b)) => out.name = text(b),
            (2, Value::Bytes(b)) => raw.push(b),
            (3, Value::Bytes(b)) => keys.push(text(b)),
            (4, Value::Bytes(b)) => values.push(Fields(b).next().map_or(String::new(), |(kind, v)| match v {
                Value::Bytes(b) if kind == 1 => text(b),
                Value::Number(n) if kind == 6 => zigzag(n).to_string(),
                Value::Number(n) => n.to_string(),
                Value::Bytes(_) => String::new(),
            })),
            (5, Value::Number(n)) => out.extent = (n as f32).max(1.0),
            _ => {}
        }
    }
    for b in raw {
        let mut f = Feature { shape: Shape::Point, tags: HashMap::new(), paths: Vec::new() };
        for (field, v) in Fields(b) {
            match (field, v) {
                (2, Value::Bytes(b)) => {
                    let mut it = numbers(b);
                    while let (Some(k), Some(v)) = (it.next(), it.next()) {
                        if let (Some(k), Some(v)) = (keys.get(k as usize), values.get(v as usize)) {
                            f.tags.insert(k.clone(), v.clone());
                        }
                    }
                }
                (3, Value::Number(n)) => {
                    f.shape = match n {
                        2 => Shape::Line,
                        3 => Shape::Area,
                        _ => Shape::Point,
                    }
                }
                (4, Value::Bytes(b)) => f.paths = paths(b),
                _ => {}
            }
        }
        out.features.push(f);
    }
    out
}

pub fn parse(b: &[u8]) -> Option<VectorTile> {
    let layers = Fields(b).filter_map(|(field, v)| match (field, v) {
        (3, Value::Bytes(b)) => Some(layer(b)),
        _ => None,
    });
    Some(VectorTile { layers: layers.collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(number: u8, body: &[u8]) -> Vec<u8> {
        [&[number << 3 | 2, body.len() as u8][..], body].concat()
    }

    #[test]
    fn reads_names_tags_and_a_line() {
        // Move to (2, 3), then lines by (+4, 0) and (0, -1).
        let commands = [9, 4, 6, 18, 8, 0, 0, 1];
        let feature = [field(2, &[0, 0]), vec![3 << 3, 2], field(4, &commands)].concat();
        let body = [field(1, b"roads"), field(2, &feature), field(3, b"name"), field(4, &field(1, b"High Street"))].concat();
        let t = parse(&field(3, &body)).unwrap();
        let f = &t.layers[0].features[0];
        assert_eq!((t.layers[0].name.as_str(), f.shape, f.tag("name")), ("roads", Shape::Line, "High Street"));
        assert_eq!(f.paths, [[[2.0, 3.0], [6.0, 3.0], [6.0, 2.0]]]);
    }

    #[test]
    fn damaged_data_never_panics() {
        let good: Vec<u8> = (0..200u32).map(|i| (i * 73 % 251) as u8).collect();
        for n in 0..good.len() {
            let _ = parse(&good[n..]);
            let _ = parse(&field(3, &good[n..].iter().copied().take(100).collect::<Vec<_>>()));
        }
    }
}
