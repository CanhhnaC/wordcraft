//! Other people's carets in a co-edited document: a bar in each person's colour where their caret
//! is, with their name in a tab above it, and their selection shaded in that colour.

use craft::behavior::{Input, Metrics, Sense};
use craft::pages::ui::PageBody;
use craft::ui::contract::{Common, Component, Cx, MeasureCx, PaintUi, Props as _, Role, Show as _};
use craft::ui::primitives::{PaintShape, StrokeWidth, TextRun};
use craft::ui::runtime::env::Label;
use craft::ui::style::{ComponentStyle, DataColor, StyleColor, StyleCx, TypeRole};
use egui::{Color32, CornerRadius, Pos2, Rect, Ui, pos2, vec2};
use wordcraft_layout::DocLayout;

use super::WordApp;

/// Where one person's caret and selection are drawn.
struct Mark {
    bar: [Pos2; 2],
    selection: Vec<Rect>,
    color: Color32,
    name: String,
}

/// How much of a person's colour shades their selection.
const SELECTION_ALPHA: u8 = 56;

/// Paints the carets of the other people in the open document's room over the pages of `body`.
pub(super) fn show(app: &WordApp, ui: &mut Ui, layout: &DocLayout, body: &PageBody<'_>) {
    let carets = app.session.collab_carets();
    if carets.is_empty() {
        return;
    }
    let marks: Vec<Mark> = carets
        .into_iter()
        .filter_map(|c| {
            let at = layout.caret_on(&c.head, app.session.page_hint)?;
            let pr = body.pages.iter().find(|p| p.page == at.page)?;
            let scale = pr.scale as f32;
            let x = (pr.rect.min.x + at.x * scale).round() + 0.5;
            let y0 = pr.rect.min.y + at.top * scale;
            let [r, g, b] = c.color;
            let selection = if c.anchor == c.head {
                Vec::new()
            } else {
                super::screen_rects(&layout.selection_rects(&app.session.doc, &c.anchor, &c.head, app.session.page_hint), body.pages)
            };
            Some(Mark { bar: [pos2(x, y0), pos2(x, y0 + at.height * scale)], selection, color: Color32::from_rgb(r, g, b), name: c.name })
        })
        .collect();
    if !marks.is_empty() {
        RemoteCarets::new(tl!("Other people's cursors").to_string(), marks).show_at(ui, body.rect);
    }
}

/// The look of the carets: the name tab's size, and the name's ink on a person's colour.
#[derive(Clone, Debug, PartialEq, ComponentStyle)]
struct RemoteCaretsStyle {
    #[style(metrics)]
    metrics: Metrics,
    tab_height: f32,
    pad: f32,
    radius: f32,
    on_color: StyleColor,
}

#[derive(craft::ui::contract::Component, craft::ui::contract::Props)]
#[component(canvas_control)]
struct RemoteCarets {
    #[common]
    common: Common,
    marks: Vec<Mark>,
}

impl RemoteCarets {
    fn new(label: impl Into<Label>, marks: Vec<Mark>) -> Self {
        RemoteCarets { common: Common::new(), marks }.label(label)
    }
}

impl Component for RemoteCarets {
    const ROLE: Role = Role::None;
    const PARTS: bool = false;
    const STOPS: bool = false;
    const INPUT: Input = Input::Display;
    const SHOWS_LABEL: bool = false;
    const OVERLAYS: bool = false;
    type Style = RemoteCaretsStyle;
    type Output = egui::Response;

    fn style(cx: &StyleCx<'_>, _: RemoteCaretsStyleKey) -> RemoteCaretsStyle {
        let t = cx.tokens;
        RemoteCaretsStyle {
            metrics: Metrics::new(),
            tab_height: t.size.handle.sm.max(t.size.icon.sm),
            pad: t.space.pad.chip,
            radius: t.shape.radius.sm,
            on_color: cx.color(t.color.text.on_strong),
        }
    }

    fn measure(&mut self, _: &MeasureCx<'_, Self>) -> egui::Vec2 {
        egui::Vec2::ZERO
    }

    fn sense(&self) -> Sense {
        Sense::empty()
    }

    fn paint(&mut self, ui: &mut PaintUi<'_>, cx: &Cx<'_, Self>) {
        let draw = ui.draw();
        let style = cx.style;
        for m in &self.marks {
            let [r, g, b, _] = m.color.to_array();
            let shade = DataColor::new(Color32::from_rgba_unmultiplied(r, g, b, SELECTION_ALPHA));
            for rect in &m.selection {
                draw.data_fill(&PaintShape::Rect(*rect, CornerRadius::ZERO), shade);
            }
            let color = DataColor::new(m.color);
            draw.stroke(&PaintShape::Path(m.bar.to_vec()), StrokeWidth::Medium, color);
            let run = TextRun::new(m.name.as_str()).role(TypeRole::Caption).color(style.on_color);
            let width = draw.layout(&run, f32::INFINITY).galley.size().x + 2.0 * style.pad;
            let top = m.bar[0].y - style.tab_height;
            let tab = Rect::from_min_size(pos2(m.bar[0].x - 0.5, top), vec2(width, style.tab_height));
            draw.data_fill(&PaintShape::Rect(tab, CornerRadius::from(style.radius)), color);
            draw.text(tab.shrink2(vec2(style.pad, 0.0)), &run);
        }
    }

    fn finish(self, cx: Cx<'_, Self>) -> egui::Response {
        cx.response.clone()
    }
}
