//! Headless NMS window model for the quest probe.
//!
//! The server's NMS protocol is documented in zone/nms_window.h. This module
//! parses OP_NMSWindowData (0x140a) just far enough to inspect widget/canvas
//! text and click actions; it deliberately does not render anything.

use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct NmsWidget {
    pub kind: u8,
    pub text: String,
    pub action: u16,
}

#[derive(Debug, Clone, Default)]
pub struct NmsWindow {
    pub id: u32,
    pub key: String,
    pub title: String,
    pub widgets: Vec<NmsWidget>,
    /// Text pieces by canvas widget index. Replaced on every FRAME so a ticker
    /// does not accumulate every historical label.
    pub canvas_text: HashMap<u16, Vec<String>>,
    /// Clickable canvas pieces: (action, x, y, w, h).
    pub canvas_clicks: HashMap<u16, Vec<(u16, i16, i16, i16, i16)>>,
}

#[derive(Debug, Default)]
pub struct NmsState {
    pub windows: HashMap<u32, NmsWindow>,
    pub last: Option<u32>,
    pub hello_sent: bool,
}

impl NmsState {
    pub fn handle(&mut self, data: &[u8]) {
        let mut r = Reader::new(data);
        while r.remaining() > 0 {
            let Some(msg) = r.u8() else { break };
            match msg {
                1 => {
                    let Some(id) = r.u32() else { break };
                    let Some(key) = r.string() else { break };
                    let Some(title) = r.string() else { break };
                    let Some(_w) = r.u16() else { break };
                    let Some(_h) = r.u16() else { break };
                    let Some(_flags) = r.u8() else { break };
                    self.windows.insert(
                        id,
                        NmsWindow {
                            id,
                            key,
                            title,
                            ..Default::default()
                        },
                    );
                    self.last = Some(id);
                }
                2 => {
                    let Some(id) = r.u32() else { break };
                    self.windows.remove(&id);
                    if self.last == Some(id) {
                        self.last = None;
                    }
                }
                3 => {
                    let Some(id) = r.u32() else { break };
                    if let Some(w) = self.windows.get_mut(&id) {
                        w.widgets.clear();
                        w.canvas_text.clear();
                        w.canvas_clicks.clear();
                    }
                }
                4 | 5 => {
                    let Some(id) = r.u32() else { break };
                    let Some(index) = r.u16() else { break };
                    let Some(kind) = r.u8() else { break };
                    if msg == 4 {
                        let Some(_same_line) = r.u8() else { break };
                    }
                    let Some((text, action)) = read_widget_payload(&mut r, kind) else {
                        break;
                    };
                    let w = self.windows.entry(id).or_insert_with(|| NmsWindow {
                        id,
                        ..Default::default()
                    });
                    if w.widgets.len() <= index as usize {
                        w.widgets
                            .resize(index as usize + 1, NmsWidget::default());
                    }
                    w.widgets[index as usize] = NmsWidget { kind, text, action };
                }
                6 => {
                    let Some(id) = r.u32() else { break };
                    let Some(_bg) = r.u32() else { break };
                    let Some(_border) = r.u32() else { break };
                    let Some(_round) = r.u8() else { break };
                    let Some(_px) = r.u8() else { break };
                    self.windows.entry(id).or_insert_with(|| NmsWindow {
                        id,
                        ..Default::default()
                    });
                }
                7 => {
                    let Some(id) = r.u32() else { break };
                    let Some(index) = r.u16() else { break };
                    let Some(count) = r.u16() else { break };
                    let mut texts = Vec::new();
                    let mut clicks = Vec::new();
                    let mut ok = true;
                    for _ in 0..count {
                        let Some(piece_type) = r.u8() else {
                            ok = false;
                            break;
                        };
                        let (Some(x), Some(y), Some(a), Some(b)) =
                            (r.i16(), r.i16(), r.i16(), r.i16())
                        else {
                            ok = false;
                            break;
                        };
                        let Some(_argb) = r.u32() else {
                            ok = false;
                            break;
                        };
                        let (Some(aux), Some(_aux2), Some(_aux3)) =
                            (r.u16(), r.u16(), r.u16())
                        else {
                            ok = false;
                            break;
                        };
                        let mut text = String::new();
                        if matches!(piece_type, 6 | 7 | 8 | 10) {
                            let Some(s) = r.string() else {
                                ok = false;
                                break;
                            };
                            text = s;
                        }
                        match piece_type {
                            6 | 7 | 8 => {
                                if !text.is_empty() {
                                    texts.push(text);
                                }
                            }
                            9 => clicks.push((aux, x, y, a, b)),
                            _ => {}
                        }
                    }
                    if !ok {
                        break;
                    }
                    let w = self.windows.entry(id).or_insert_with(|| NmsWindow {
                        id,
                        ..Default::default()
                    });
                    w.canvas_text.insert(index, texts);
                    w.canvas_clicks.insert(index, clicks);
                }
                _ => break,
            }
        }
    }

    pub fn has(&self, needle: &str) -> bool {
        let needle = needle.to_ascii_lowercase();
        self.windows.values().any(|w| {
            w.key.to_ascii_lowercase().contains(&needle)
                || w.title.to_ascii_lowercase().contains(&needle)
                || w.widgets
                    .iter()
                    .any(|wg| wg.text.to_ascii_lowercase().contains(&needle))
                || w.canvas_text.values().flatten().any(|t| {
                    t.to_ascii_lowercase().contains(&needle)
                })
        })
    }

    pub fn window_id(&self) -> Option<u32> {
        self.last.or_else(|| self.windows.keys().copied().next())
    }

    pub fn window_key(&self) -> Option<&str> {
        self.window_id()
            .and_then(|id| self.windows.get(&id))
            .map(|w| w.key.as_str())
    }

    /// All visible text, for assertions and dumps.
    pub fn text(&self) -> Vec<String> {
        let mut out = Vec::new();
        for w in self.windows.values() {
            if !w.key.is_empty() {
                out.push(format!("WINDOW {} {}", w.key, w.title));
            }
            for wg in &w.widgets {
                if !wg.text.is_empty() {
                    out.push(wg.text.clone());
                }
            }
            for line in w.canvas_text.values().flatten() {
                out.push(line.clone());
            }
        }
        out
    }

    pub fn dump(&self) {
        for w in self.windows.values() {
            println!(
                "nms| window {} key='{}' title='{}' widgets={}",
                w.id,
                w.key,
                w.title,
                w.widgets.len()
            );
            for (i, wg) in w.widgets.iter().enumerate() {
                if !wg.text.is_empty() || wg.action != 0 {
                    println!(
                        "nms|   widget {} kind={} action={} text={}",
                        i, wg.kind, wg.action, wg.text
                    );
                }
            }
            for (i, lines) in &w.canvas_text {
                for line in lines {
                    println!("nms|   canvas {} text={}", i, line);
                }
            }
            for (i, clicks) in &w.canvas_clicks {
                for (action, x, y, a, b) in clicks {
                    println!(
                        "nms|   canvas {} click action={} rect={},{} {},{}",
                        i, action, x, y, a, b
                    );
                }
            }
        }
    }

    pub fn click_action(&self, label: &str) -> Option<(u8, u16)> {
        let needle = label.to_ascii_lowercase();
        for w in self.windows.values() {
            for wg in &w.widgets {
                if wg.kind == 5 && wg.text.to_ascii_lowercase().contains(&needle) {
                    return Some((1, wg.action));
                }
            }
            // Canvas buttons are text pieces plus clickable pieces. Without
            // layout hit-testing, accept the first clickable on a canvas whose
            // text includes the label.
            for (index, lines) in &w.canvas_text {
                if lines
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(&needle))
                {
                    if let Some(clicks) = w.canvas_clicks.get(index) {
                        if let Some((action, ..)) = clicks.first() {
                            return Some((6, *action));
                        }
                    }
                }
            }
            for clicks in w.canvas_clicks.values() {
                if let Some((action, ..)) = clicks.first() {
                    return Some((6, *action));
                }
            }
        }
        None
    }
}

fn read_widget_payload(r: &mut Reader<'_>, kind: u8) -> Option<(String, u16)> {
    match kind {
        1 | 2 => {
            r.u32()?;
            r.u8()?;
            Some((r.string()?, 0))
        }
        3 | 4 => Some((String::new(), 0)),
        5 => {
            let text = r.string()?;
            r.u32()?;
            let action = r.u16()?;
            r.u8()?;
            Some((text, action))
        }
        6 => {
            let _cols = r.u8()?;
            let count = r.u16()?;
            let mut text = String::new();
            for _ in 0..count {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&r.string()?);
            }
            Some((text, 0))
        }
        7 => {
            r.f32()?;
            Some((r.string()?, 0))
        }
        8 => {
            let action = r.u16()?;
            r.u8()?;
            Some((r.string()?, action))
        }
        9 => {
            r.u32()?;
            r.u8()?;
            Some((String::new(), 0))
        }
        10 => {
            r.u32()?;
            Some((r.string()?, 0))
        }
        11 => {
            r.u16()?;
            r.u16()?;
            Some((String::new(), 0))
        }
        _ => None,
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn u8(&mut self) -> Option<u8> {
        let v = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }

    fn u16(&mut self) -> Option<u16> {
        let bytes = self.data.get(self.pos..self.pos + 2)?;
        self.pos += 2;
        Some(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn i16(&mut self) -> Option<i16> {
        self.u16().map(|v| v as i16)
    }

    fn u32(&mut self) -> Option<u32> {
        let bytes = self.data.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn f32(&mut self) -> Option<f32> {
        self.u32().map(f32::from_bits)
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u16()? as usize;
        let bytes = self.data.get(self.pos..self.pos + len)?;
        self.pos += len;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal encoder for the documented message stream.
    #[derive(Default)]
    struct Wire(Vec<u8>);

    impl Wire {
        fn u8(mut self, v: u8) -> Self {
            self.0.push(v);
            self
        }
        fn u16(mut self, v: u16) -> Self {
            self.0.extend_from_slice(&v.to_le_bytes());
            self
        }
        fn i16(mut self, v: i16) -> Self {
            self.0.extend_from_slice(&v.to_le_bytes());
            self
        }
        fn u32(mut self, v: u32) -> Self {
            self.0.extend_from_slice(&v.to_le_bytes());
            self
        }
        fn string(mut self, s: &str) -> Self {
            self.0.extend_from_slice(&(s.len() as u16).to_le_bytes());
            self.0.extend_from_slice(s.as_bytes());
            self
        }
        /// A canvas piece: type, rect, color, aux words, then text pieces.
        fn piece(self, kind: u8, aux: u16, text: &str) -> Self {
            let w = self
                .u8(kind)
                .i16(10)
                .i16(20)
                .i16(30)
                .i16(12)
                .u32(0xffff_ffff)
                .u16(aux)
                .u16(0)
                .u16(0);
            if matches!(kind, 6 | 7 | 8 | 10) {
                w.string(text)
            } else {
                w
            }
        }
    }

    fn open(id: u32, key: &str, title: &str) -> Wire {
        Wire::default()
            .u8(1)
            .u32(id)
            .string(key)
            .string(title)
            .u16(320)
            .u16(200)
            .u8(0)
    }

    #[test]
    fn open_widget_and_canvas_pieces_are_visible() {
        let wire = open(7, "loot_offers", "Loot")
            .u8(4) // MSG_WIDGET
            .u32(7)
            .u16(0)
            .u8(5) // button
            .u8(1)
            .string("Take")
            .u32(0)
            .u16(42)
            .u8(0)
            .u8(7) // MSG_FRAME
            .u32(7)
            .u16(1)
            .u16(2)
            .piece(6, 0, "Copper Coin")
            .piece(9, 9, "")
            .0;
        let mut state = NmsState::default();
        state.handle(&wire);
        assert_eq!(state.window_key(), Some("loot_offers"));
        assert!(state.has("take"), "widget text is searchable");
        assert!(state.has("copper coin"), "canvas text is searchable");
        assert_eq!(state.click_action("take"), Some((1, 42)));
        let window = state.windows.get(&7).expect("window kept");
        assert_eq!(window.canvas_text[&1], vec!["Copper Coin".to_string()]);
        assert!(window.canvas_clicks[&1].iter().any(|c| c.0 == 9));
    }

    #[test]
    fn close_drops_the_window() {
        let wire = open(3, "vendor", "Vendor").u8(2).u32(3).0;
        let mut state = NmsState::default();
        state.handle(&wire);
        assert!(state.windows.is_empty());
        assert_eq!(state.window_key(), None);
    }

    #[test]
    fn truncated_tail_keeps_the_messages_before_it() {
        let mut wire = open(9, "forge", "Forge").0;
        wire.extend_from_slice(&[4, 9, 0, 0, 0]); // half a MSG_WIDGET
        let mut state = NmsState::default();
        state.handle(&wire);
        let window = state.windows.get(&9).expect("open survived");
        assert!(window.widgets.is_empty());
    }

    #[test]
    fn reframe_replaces_previous_canvas_text() {
        let first = open(1, "ticker", "Ticker")
            .u8(7)
            .u32(1)
            .u16(0)
            .u16(1)
            .piece(6, 0, "old label")
            .0;
        let second = Wire::default()
            .u8(7)
            .u32(1)
            .u16(0)
            .u16(1)
            .piece(6, 0, "new label")
            .0;
        let mut state = NmsState::default();
        state.handle(&first);
        state.handle(&second);
        let window = state.windows.get(&1).expect("window");
        assert_eq!(window.canvas_text[&0], vec!["new label".to_string()]);
    }
}