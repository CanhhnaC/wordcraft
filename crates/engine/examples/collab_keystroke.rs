//! Whole-keystroke timing in a room: a command through `Session::run`, the flush into the room,
//! and the same change applied by a second session, on documents rich in styles and pictures.
//!
//! `cargo run --release -p wordcraft-engine --example collab_keystroke -- [plain|styled|pictures] [keys]`

use std::time::Instant;

use serde_json::json;
use wordcraft_engine::doc::{CharProps, Document, Pos};
use wordcraft_engine::{CollabLink, Session};

const PARAGRAPHS: usize = 1_500;
const WORDS: usize = 60;
const TABLES: usize = 150;

fn build(kind: &str) -> Document {
    let line = (0..WORDS).map(|w| format!("word{w}")).collect::<Vec<_>>().join(" ");
    let text = vec![line.as_str(); PARAGRAPHS].join("\n");
    let mut doc = Document::from_text(&text);
    if kind == "plain" {
        return doc;
    }
    if kind == "tables" {
        for t in 0..TABLES {
            let at = (t * PARAGRAPHS / TABLES) + t;
            doc.insert_block(
                wordcraft_engine::doc::StoryRef::Body,
                &wordcraft_engine::doc::Path::top(at),
                wordcraft_engine::doc::Block::Table(wordcraft_engine::doc::Table::new(8, 6, 400.0)),
            )
            .unwrap();
        }
        return doc;
    }
    let fonts = ["Arial", "Times New Roman", "Courier New", "Calibri"];
    for p in 0..PARAGRAPHS {
        let mut at = 0;
        for w in 0..WORDS {
            let len = format!("word{w}").len();
            if w % 3 == 0 {
                let (a, b) = (Pos::body(p, at), Pos::body(p, at + len));
                let k = (p + w) % 7;
                let f = &|c: &mut CharProps| {
                    c.bold = Some(k % 2 == 0);
                    c.italic = Some(k % 3 == 0);
                    c.size = Some(9.0 + k as f32);
                    c.font = Some(fonts[k % fonts.len()].to_owned());
                    c.strike = Some(k == 5);
                };
                doc.format_range(&a, &b, f).unwrap();
            }
            at += len + 1;
        }
    }
    doc
}

fn png(n: usize) -> String {
    let mut img = image::RgbImage::new(16, 16);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = image::Rgb([(n * 7 % 256) as u8, (x * 15) as u8, (y as usize * 15 + n) as u8]);
    }
    let bytes = wordcraft_geom::picture::encode_format(&image::DynamicImage::from(img), image::ImageFormat::Png).unwrap();
    base64(&bytes)
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

fn stats(label: &str, mut ms: Vec<f64>) {
    ms.sort_by(f64::total_cmp);
    let med = ms[ms.len() / 2];
    let p99 = ms[(ms.len() * 99 / 100).min(ms.len() - 1)];
    println!("{label:<34} median {med:>7.3} ms   p99 {p99:>7.3} ms   max {:>7.3} ms", ms[ms.len() - 1]);
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let kind = args.first().map_or("styled", String::as_str);
    let keys: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(300);
    let mut s = Session::new(build(kind));
    if kind == "pictures" {
        for n in 0..60 {
            let block = (n * 25) % PARAGRAPHS;
            s.run("caret.set", &json!({"pos": {"story": "body", "path": [block], "off": 0}})).map_err(|e| e.to_string())?;
            s.run("insert.picture", &json!({"data": png(n), "width": 30})).map_err(|e| e.to_string())?;
        }
    }
    let mid = PARAGRAPHS / 2;
    let caret_path = if kind == "tables" { json!([(TABLES / 2) * PARAGRAPHS / TABLES + TABLES / 2, 2, 3, 0]) } else { json!([mid]) };
    s.run("caret.set", &json!({"pos": {"story": "body", "path": caret_path, "off": 0}})).map_err(|e| e.to_string())?;
    let mut bare = Vec::with_capacity(keys);
    for _ in 0..keys {
        let t = Instant::now();
        s.run("text.insert", &json!({"text": "a"})).map_err(|e| e.to_string())?;
        s.collab_take_local();
        bare.push(t.elapsed().as_secs_f64() * 1e3);
    }

    let link = CollabLink::new();
    s.collab_seed(link).map_err(|e| e.to_string())?;
    let seed = s.collab_take_local().ok_or("no seed")?;
    let uploads = s.collab_uploads();
    let other = CollabLink::new();
    other.receive(&seed);
    let mut peer = Session::new(Document::default());
    peer.collab_join(other).map_err(|e| e.to_string())?;
    for (_, bytes) in uploads {
        peer.collab_add_blob(bytes.to_vec());
    }
    s.run("caret.set", &json!({"pos": {"story": "body", "path": caret_path, "off": 0}})).map_err(|e| e.to_string())?;
    let (mut whole, mut remote, mut size) = (Vec::new(), Vec::new(), 0usize);
    let mut run_only = Vec::new();
    for _ in 0..keys {
        let t = Instant::now();
        s.run("text.insert", &json!({"text": "a"})).map_err(|e| e.to_string())?;
        let ran = t.elapsed().as_secs_f64() * 1e3;
        let bytes = s.collab_take_local().ok_or("no update")?;
        whole.push(t.elapsed().as_secs_f64() * 1e3);
        run_only.push(ran);
        size = bytes.len();
        let t = Instant::now();
        peer.collab_receive(&bytes);
        remote.push(t.elapsed().as_secs_f64() * 1e3);
    }
    for queued in [1usize, 5, 20] {
        let (mut frames, mut sync_ms) = (0usize, Vec::new());
        for _ in 0..(keys / queued).max(3) {
            for _ in 0..queued {
                s.run("text.insert", &json!({"text": "a"})).map_err(|e| e.to_string())?;
                let bytes = s.collab_take_local().ok_or("no update")?;
                peer.collab_link().ok_or("no link")?.receive(&bytes);
            }
            let t = Instant::now();
            peer.collab_sync();
            sync_ms.push(t.elapsed().as_secs_f64() * 1e3);
            frames += 1;
        }
        let per_update: Vec<f64> = sync_ms.iter().map(|m| m / queued as f64).collect();
        let _ = frames;
        stats(&format!("{queued} queued: one frame"), sync_ms);
        stats(&format!("{queued} queued: per update"), per_update);
    }
    println!("{kind}: {} blocks, {} media, {keys} keystrokes, update {size} B", s.doc.body.len(), s.doc.media.len());
    stats("keystroke without a room", bare);
    stats("keystroke in a room (run + flush)", whole);
    stats("  of which the command and its sync", run_only);
    stats("other person applies it", remote);
    Ok(())
}
