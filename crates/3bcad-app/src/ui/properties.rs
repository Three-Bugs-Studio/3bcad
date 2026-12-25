//! Properties panel: parameters of the selected feature, or the active sketch tool and selection.

use crate::i18n::{tr, trf};
use eframe::egui::{self, Color32, RichText};
use threebcad_core::holes;
use threebcad_core::*;
use threebcad_sketch::tools::Item;
use threebcad_sketch::{text, Status};

use crate::app::{App, ModelRef};
use crate::ui::sketch_mode::{fmt_value, SketchSession, Tool};

/// Undo-merge key: one undo step per feature while a value is being dragged.
fn key(id: FeatureId, param: usize) -> u64 {
    ((id.index() as u64) << 16) | param as u64
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    if let Some(session) = &mut app.sketch {
        egui::SidePanel::right("property_manager")
            .resizable(true)
            .default_width(260.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| sketch_panel(session, ui))
            });
        return;
    }
    if app.selected.is_none() {
        // The panel stays even with nothing to show: if it came and went with the selection, the
        // viewport would resize and the model jump under the cursor between two clicks.
        let target = app.sketch_target().map(|(_, name, _)| name);
        let picked: Vec<String> = app.selection.iter().map(|r| app.describe(*r)).collect();
        let mut start = false;
        let edges = app.selection.iter().all(|r| matches!(r, ModelRef::Edge { .. }));
        let mut whole = false;
        egui::SidePanel::right("property_manager")
            .default_width(260.0)
            .show(ctx, |ui| {
                ui.heading(tr("Selection"));
                ui.separator();
                match &target {
                    Some(name) => {
                        ui.label(name);
                        start = ui.button(tr("✏ Sketch on it")).clicked();
                    }
                    None if picked.is_empty() => {
                        ui.weak(tr(
                            "Nothing selected. Click a face, edge or plane, or a feature in the tree to edit it.",
                        ));
                    }
                    None => {
                        for d in &picked {
                            ui.label(d);
                        }
                        whole = edges
                            && ui
                                .button(tr("Select loop"))
                                .on_hover_text(tr("Every edge round the face; again for the face on the other side"))
                                .clicked();
                    }
                }
            });
        if start {
            app.start_sketch();
        }
        if whole {
            app.select_loop();
        }
        return;
    }
    feature_panel(app, ctx);
}

/// What the current model selection offers to a feature's "Use selection" buttons.
pub(crate) struct Picks {
    pub faces: Vec<FaceRef>,
    pub edges: Vec<EdgeRef>,
    pub vertex: Option<VertexRef>,
    pub axis: Option<(AxisRef, String)>,
    pub plane: Option<(PlaneRef, String)>,
    pub point: Option<(PointRef, String)>,
    pub feature: Option<FeatureId>,
}

fn picks(app: &App) -> Picks {
    Picks {
        faces: app.selected_faces(),
        edges: app.selected_edges(false),
        vertex: app.selected_vertices().into_iter().next(),
        axis: app
            .selection
            .iter()
            .find_map(|&r| app.axis_ref_of(r).map(|a| (a, app.describe(r)))),
        plane: app
            .selection
            .iter()
            .find_map(|&r| app.plane_ref_of(r).map(|(_, p)| (p, app.describe(r)))),
        point: app
            .selection
            .iter()
            .find_map(|&r| app.point_ref_of(r).map(|p| (p, app.describe(r)))),
        feature: None,
    }
}

/// Edits made by the panel: the new feature kind, and whether a value is being dragged.
/// A model parameter: a typed value counts once it is finished, not at every key press, which
/// would rebuild the part and add an undo step each time.
pub(crate) fn number<Num: egui::emath::Numeric>(v: &mut Num) -> egui::DragValue<'_> {
    egui::DragValue::new(v).update_while_editing(false)
}

thread_local! {
    static UNITS: std::cell::Cell<Units> = std::cell::Cell::new(Units::default());
}

/// The open part's units, used by every length field and dimension label (set once a frame).
pub(crate) fn set_units(u: Units) {
    UNITS.with(|c| c.set(u));
}

pub(crate) fn units() -> Units {
    UNITS.with(std::cell::Cell::get)
}

/// A length field: stores mm, shows document units and reads typed ones ("1in", "2.5 cm").
pub(crate) fn length(v: &mut f64) -> egui::DragValue<'_> {
    let u = units();
    number(v)
        .custom_formatter(move |mm, _| u.length(mm))
        .custom_parser(move |s| u.parse_length(s))
}

pub(crate) struct Ed {
    pub changed: bool,
    dragging: bool,
    drag_ended: bool,
}

impl Ed {
    pub fn track(&mut self, r: egui::Response) -> egui::Response {
        if r.changed() {
            self.changed = true;
        }
        self.watch_drag(&r);
        r
    }

    fn watch_drag(&mut self, r: &egui::Response) {
        self.dragging |= r.dragged();
        self.drag_ended |= r.drag_stopped();
    }

    pub fn length(&mut self, ui: &mut egui::Ui, label: &str, v: &mut f64, min: f64) {
        ui.horizontal(|ui| {
            ui.label(tr(label));
            self.track(ui.add(length(v).speed(0.1).range(min..=10_000.0)));
        });
    }

    pub fn angle(&mut self, ui: &mut egui::Ui, label: &str, rad: &mut f64, range: std::ops::RangeInclusive<f64>) {
        ui.horizontal(|ui| {
            ui.label(tr(label));
            let mut deg = rad.to_degrees();
            if self
                .track(ui.add(number(&mut deg).speed(0.5).range(range).suffix("°")))
                .changed()
            {
                *rad = deg.to_radians();
            }
        });
    }

    pub fn check(&mut self, ui: &mut egui::Ui, v: &mut bool, label: &str) {
        self.track(ui.checkbox(v, tr(label)));
    }

    pub fn count(&mut self, ui: &mut egui::Ui, label: &str, v: &mut usize) {
        ui.horizontal(|ui| {
            ui.label(tr(label));
            self.track(ui.add(number(v).range(1..=500)));
        });
    }

    pub fn button(&mut self, ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
        let clicked = ui.add_enabled(enabled, egui::Button::new(tr(label))).clicked();
        self.changed |= clicked;
        clicked
    }
}

pub(crate) fn describe_plane(h: &History, p: &PlaneRef) -> String {
    match p {
        PlaneRef::Std(s) => tr(s.name()).into(),
        PlaneRef::Face(f) => trf(
            "a face of {}",
            &[&h.get(f.tag.feature).map_or("?", |x| x.name.as_str())],
        ),
        PlaneRef::Feature(id) => h.get(*id).map_or("?".into(), |f| f.name.clone()),
    }
}

fn describe_axis(h: &History, a: &AxisRef) -> String {
    match a {
        AxisRef::Std(i) => tr(["X axis", "Y axis", "Z axis"][(*i as usize).min(2)]).into(),
        AxisRef::Edge(e) => trf(
            "an edge of {}",
            &[&h.get(e.faces[0].feature).map_or("?", |x| x.name.as_str())],
        ),
        AxisRef::Face(f) => trf(
            "a face of {}",
            &[&h.get(f.tag.feature).map_or("?", |x| x.name.as_str())],
        ),
        AxisRef::Feature(id) => h.get(*id).map_or("?".into(), |f| f.name.clone()),
    }
}

pub(crate) fn axis_editor(ed: &mut Ed, ui: &mut egui::Ui, h: &History, axis: &mut AxisRef, p: &Picks, label: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(format!("{}: {}", tr(label), describe_axis(h, axis)));
        for (i, n) in ["X", "Y", "Z"].iter().enumerate() {
            if ed.button(ui, n, true) {
                *axis = AxisRef::Std(i as u8);
            }
        }
        if ed.button(ui, "Use selection", p.axis.is_some()) {
            *axis = p.axis.clone().unwrap().0;
        }
    });
}

pub(crate) fn plane_editor(ed: &mut Ed, ui: &mut egui::Ui, h: &History, plane: &mut PlaneRef, p: &Picks, label: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(format!("{}: {}", tr(label), describe_plane(h, plane)));
        if ed.button(ui, "Use selection", p.plane.is_some()) {
            *plane = p.plane.clone().unwrap().0;
        }
    });
}

fn end_editor(ed: &mut Ed, ui: &mut egui::Ui, id: &str, end: &mut End, p: &Picks) {
    let options: Vec<End> = {
        let depth = match end {
            End::Blind(d) | End::MidPlane(d) => *d,
            End::OffsetFromSurface(_, d) => *d,
            _ => 10.0,
        };
        let mut v = vec![End::Blind(depth), End::ThroughAll, End::UpToNext, End::MidPlane(depth)];
        if let Some(vx) = &p.vertex {
            v.push(End::UpToVertex(vx.clone()));
        }
        if let Some(f) = p.faces.first() {
            v.push(End::UpToSurface(f.clone()));
            v.push(End::OffsetFromSurface(f.clone(), 1.0));
        }
        v
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(end.name())
        .show_ui(ui, |ui| {
            for o in options {
                let name = o.name();
                if ui.selectable_label(end.name() == name, name).clicked() && end.name() != name {
                    *end = o;
                    ed.changed = true;
                }
            }
        });
    match end {
        End::Blind(d) | End::MidPlane(d) => ed.length(ui, "Depth", d, 0.001),
        End::OffsetFromSurface(_, d) => {
            ui.horizontal(|ui| {
                ui.label(tr("Offset"));
                ed.track(ui.add(length(d).speed(0.1)));
            });
        }
        End::UpToVertex(_) | End::UpToSurface(_) => {
            ui.weak(tr(
                "Select another vertex/face and pick the condition again to change it.",
            ));
        }
        _ => {}
    }
}

pub(crate) fn refs_line(ed: &mut Ed, ui: &mut egui::Ui, what: &str, n: usize, avail: bool) -> bool {
    let mut take = false;
    ui.horizontal(|ui| {
        ui.label(format!("{n} {what}"));
        take = ed.button(ui, "Use selection", avail);
    });
    take
}

/// How far from each corner of a fillet the rounding of each edge stops (0: as near as it fits).
fn setbacks_editor(ed: &mut Ed, ui: &mut egui::Ui, corners: &[Corner], setbacks: &mut Vec<Setback>) {
    egui::CollapsingHeader::new(tr("Corner setbacks"))
        .id_salt("setbacks")
        .show(ui, |ui| {
            for c in corners {
                ui.strong(trf("Corner at {}", &[&place(c.at)]));
                for (edge, mid) in &c.edges {
                    let mine = |s: &Setback| s.vertex == c.vertex && s.edge == *edge;
                    let was = setbacks.iter().find(|s| mine(s)).map_or(0.0, |s| s.distance);
                    let mut distance = was;
                    ed.length(ui, &trf("Edge through {}", &[&place(*mid)]), &mut distance, 0.0);
                    if distance != was {
                        setbacks.retain(|s| !mine(s));
                        if distance > 0.0 {
                            setbacks.push(Setback {
                                vertex: c.vertex.clone(),
                                edge: edge.clone(),
                                distance,
                            });
                        }
                    }
                }
            }
        });
}

/// The radius of each edge of a fillet; the ones without their own follow `common`.
fn radii_editor(
    ed: &mut Ed,
    ui: &mut egui::Ui,
    edges: &[(EdgeRef, [f64; 3])],
    common: f64,
    radii: &mut Vec<EdgeRadius>,
) {
    egui::CollapsingHeader::new(tr("Radius of each edge"))
        .id_salt("radii")
        .show(ui, |ui| {
            for (edge, mid) in edges {
                let mine = radii.iter().position(|r| r.edge == *edge);
                let mut radius = mine.map_or(common, |i| radii[i].radius);
                ui.horizontal(|ui| {
                    ed.length(ui, &trf("Edge through {}", &[&place(*mid)]), &mut radius, 0.001);
                    match mine {
                        Some(i) => {
                            radii[i].radius = radius;
                            let reset = ui.small_button("✖").on_hover_text(tr("Use the common radius"));
                            if reset.clicked() {
                                radii.remove(i);
                                ed.changed = true;
                            }
                        }
                        None if radius != common => radii.push(EdgeRadius {
                            edge: edge.clone(),
                            radius,
                        }),
                        None => {}
                    }
                });
            }
        });
}

fn place(p: [f64; 3]) -> String {
    p.map(|v| units().length(v)).join(", ")
}

fn parse_list(s: &str) -> Vec<Vec<usize>> {
    s.split(';')
        .filter_map(|part| {
            let v: Vec<usize> = part.split(',').filter_map(|x| x.trim().parse::<usize>().ok()).collect();
            (!v.is_empty()).then_some(v)
        })
        .collect()
}

/// A text box for a value rebuilt from the feature every frame: what is typed is kept aside until
/// focus leaves. Returns the text if it was changed.
fn list_field(ui: &mut egui::Ui, current: String) -> Option<String> {
    let id = ui.next_auto_id().with("draft");
    let mut text = ui.data(|d| d.get_temp::<String>(id)).unwrap_or_else(|| current.clone());
    let r = ui.add(egui::TextEdit::singleline(&mut text).id(id));
    if r.has_focus() {
        ui.data_mut(|d| d.insert_temp(id, text));
        return None;
    }
    ui.data_mut(|d| d.remove::<String>(id));
    (r.lost_focus() && text != current).then_some(text)
}

fn feature_panel(app: &mut App, ctx: &egui::Context) {
    let Some(id) = app.selected else { return };
    let Some(feature) = app.doc.history().get(id) else {
        return;
    };
    let name = feature.name.clone();
    let mut kind = feature.kind.clone();
    let error = app.doc.errors().get(&id).cloned();
    let warning = app.doc.warnings().get(&id).cloned();
    let status = app.doc.sketch_status(id);
    let thread = app.doc.built().threads.get(&id).cloned();
    let mut p = picks(app);
    p.feature = app.selected;
    let h = app.doc.history();

    let mut close = false;
    let mut edit_sketch = false;
    let mut sketch_dim: Option<(usize, f64)> = None;
    let mut ed = Ed {
        changed: false,
        dragging: false,
        drag_ended: false,
    };
    egui::SidePanel::right("property_manager")
        .resizable(true)
        .default_width(280.0)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading(&name);
                close = ui.small_button("✖").on_hover_text(tr("Close")).clicked();
            });
            ui.separator();
            if let Some(e) = &error {
                ui.colored_label(crate::ui::theme::ERROR, e);
                ui.weak(crate::ui::evaluate::suggestion(e));
                ui.separator();
            }
            if let Some(w) = &warning {
                ui.colored_label(Color32::from_rgb(190, 130, 20), w);
                ui.separator();
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                let from = |s: &FeatureId| format!("From: {}", h.get(*s).map_or("?", |f| f.name.as_str()));
                match &mut kind {
                    FeatureKind::Sketch { sketch, on, .. } => {
                        if let Some((s, dof)) = status {
                            ui.label(match s {
                                Status::UnderDefined => trf("Under defined ({} DOF)", &[&dof]),
                                Status::FullyDefined => "Fully defined".to_string(),
                                Status::OverDefined => "Over defined".to_string(),
                            });
                        }
                        if let Some(o) = on {
                            ui.label(format!("Follows {}", describe_plane(h, o)));
                        }
                        edit_sketch = ui.button(tr("✏ Edit Sketch")).clicked();
                        let dims: Vec<_> = sketch
                            .constraints()
                            .iter()
                            .enumerate()
                            .filter_map(|(i, c)| Some((i, c.name(), c.dimension()?, c.is_angular())))
                            .collect();
                        if !dims.is_empty() {
                            ui.label(tr("Dimensions"));
                        }
                        for (i, label, value, is_angle) in dims {
                            ui.horizontal(|ui| {
                                ui.label(label);
                                let mut shown = if is_angle { value.to_degrees() } else { value };
                                let field = if is_angle {
                                    number(&mut shown).range(-360.0..=360.0).suffix("°")
                                } else {
                                    length(&mut shown).range(0.01..=10_000.0)
                                };
                                let r = ui.add(field.speed(0.2));
                                ed.watch_drag(&r);
                                if r.changed() {
                                    sketch_dim = Some((i, if is_angle { shown.to_radians() } else { shown }));
                                }
                            });
                        }
                        let groups = sketch.pattern_groups();
                        for g in groups {
                            ui.horizontal(|ui| {
                                ui.label(format!("Pattern {} instances", g + 1));
                                let mut n = sketch.pattern_count(g);
                                if ed.track(ui.add(number(&mut n).range(2..=200))).changed() {
                                    let _ = sketch.set_pattern_count(g, n);
                                }
                            });
                        }
                    }
                    FeatureKind::Extrude(e) => {
                        ui.label(from(&e.sketch));
                        ui.label(RichText::new(tr("Direction 1")).strong());
                        end_editor(&mut ed, ui, "end1", &mut e.end, &p);
                        ed.check(ui, &mut e.reverse, "Reverse direction");
                        let mut two = e.end2.is_some();
                        if !matches!(e.end, End::MidPlane(_)) {
                            ed.check(ui, &mut two, "Direction 2");
                            if two != e.end2.is_some() {
                                e.end2 = two.then_some(End::Blind(10.0));
                            }
                            if let Some(e2) = &mut e.end2 {
                                end_editor(&mut ed, ui, "end2", e2, &p);
                            }
                        }
                        ui.separator();
                        let mut drafted = e.draft != 0.0;
                        ed.check(ui, &mut drafted, "Draft");
                        if drafted && e.draft == 0.0 {
                            e.draft = 3f64.to_radians();
                        } else if !drafted {
                            e.draft = 0.0;
                        }
                        if drafted {
                            let mut outward = e.draft < 0.0;
                            let mut a = e.draft.abs();
                            ed.angle(ui, "Angle", &mut a, 0.1..=60.0);
                            ed.check(ui, &mut outward, "Draft outward");
                            e.draft = if outward { -a } else { a };
                        }
                        let mut thin = e.thin.is_some();
                        ed.check(ui, &mut thin, "Thin feature");
                        if thin != e.thin.is_some() {
                            e.thin = thin.then_some(Thin {
                                kind: ThinKind::OneDirection,
                                t1: 1.0,
                                t2: 1.0,
                                reverse: false,
                            });
                        }
                        if let Some(t) = &mut e.thin {
                            ui.horizontal(|ui| {
                                for (k, n) in [
                                    (ThinKind::OneDirection, "One"),
                                    (ThinKind::MidPlane, "Mid"),
                                    (ThinKind::TwoDirection, "Two"),
                                ] {
                                    ed.track(ui.radio_value(&mut t.kind, k, n));
                                }
                            });
                            ed.length(ui, "Thickness", &mut t.t1, 0.001);
                            if t.kind == ThinKind::TwoDirection {
                                ed.length(ui, "Thickness 2", &mut t.t2, 0.001);
                            }
                            if t.kind == ThinKind::OneDirection {
                                ed.check(ui, &mut t.reverse, "Other side");
                            }
                        }
                        ui.separator();
                        if e.cut {
                            ed.check(ui, &mut e.flip_side, "Flip side to cut");
                        } else {
                            ed.check(ui, &mut e.merge, "Merge result");
                        }
                    }
                    FeatureKind::Revolve(r) => {
                        ui.label(from(&r.sketch));
                        let axis_name = match &r.axis {
                            None => "first centerline of the sketch".to_string(),
                            Some(RevolveAxis::SketchLine(e)) => trf("sketch line {}", &[&(e.0 + 1)]),
                            Some(RevolveAxis::Axis(a)) => describe_axis(h, a),
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.label(format!("Axis: {axis_name}"));
                            if ed.button(ui, "Centerline", r.axis.is_some()) {
                                r.axis = None;
                            }
                            for (i, n) in ["X", "Y", "Z"].iter().enumerate() {
                                if ed.button(ui, n, true) {
                                    r.axis = Some(RevolveAxis::Axis(AxisRef::Std(i as u8)));
                                }
                            }
                            if ed.button(ui, "Use selection", p.axis.is_some()) {
                                r.axis = Some(RevolveAxis::Axis(p.axis.clone().unwrap().0));
                            }
                        });
                        ed.angle(ui, "Angle", &mut r.angle, 0.1..=360.0);
                        ed.angle(ui, "Direction 2 angle", &mut r.angle2, 0.0..=360.0);
                        ed.check(ui, &mut r.reverse, "Reverse direction");
                        if !r.cut {
                            ed.check(ui, &mut r.merge, "Merge result");
                        }
                    }
                    FeatureKind::Fillet {
                        edges,
                        radius,
                        propagate,
                        setbacks,
                        faces,
                        features,
                        radii,
                        profile,
                    } => {
                        ed.length(ui, "Radius", radius, 0.001);
                        ui.horizontal(|ui| {
                            ui.label(tr("Profile"));
                            let rho = if let Profile::Conic { rho } = *profile {
                                rho
                            } else {
                                0.5
                            };
                            for (p, name) in [
                                (Profile::Circular, "Circular"),
                                (Profile::Conic { rho }, "Conic"),
                                (Profile::Curvature, "Curvature continuous"),
                            ] {
                                ed.track(ui.radio_value(profile, p, tr(name)));
                            }
                        });
                        if let Profile::Conic { rho } = profile {
                            ui.horizontal(|ui| {
                                ui.label("Rho");
                                ed.track(ui.add(number(rho).speed(0.005).range(0.05..=0.95)))
                                    .on_hover_text(tr("Higher is sharper; 0.41 is close to a circle"));
                            });
                        }
                        ed.check(ui, propagate, "Tangent propagation");
                        if refs_line(&mut ed, ui, "edges", edges.len(), !p.edges.is_empty()) {
                            *edges = p.edges.clone();
                        }
                        if refs_line(&mut ed, ui, "faces", faces.len(), !p.faces.is_empty()) {
                            *faces = p.faces.clone();
                        }
                        egui::CollapsingHeader::new(trf("Every edge of {} features", &[&features.len()]))
                            .id_salt("features")
                            .default_open(!features.is_empty())
                            .show(ui, |ui| features_editor(&mut ed, ui, h, id, features));
                        if let Some(edges) = app.doc.built().rounded.get(&id) {
                            radii_editor(&mut ed, ui, edges, *radius, radii);
                        }
                        if let Some(corners) = app.doc.built().corners.get(&id).filter(|c| !c.is_empty()) {
                            setbacks_editor(&mut ed, ui, corners, setbacks);
                        }
                    }
                    FeatureKind::Chamfer {
                        edges,
                        kind: ck,
                        d1,
                        d2,
                        angle,
                        flip,
                    } => {
                        for (k, n) in [
                            (ChamferKind::EqualDistance, "Equal distance"),
                            (ChamferKind::DistanceDistance, "Distance-distance"),
                            (ChamferKind::AngleDistance, "Angle-distance"),
                        ] {
                            ed.track(ui.radio_value(ck, k, n));
                        }
                        ed.length(ui, "Distance", d1, 0.001);
                        match ck {
                            ChamferKind::DistanceDistance => ed.length(ui, "Distance 2", d2, 0.001),
                            ChamferKind::AngleDistance => ed.angle(ui, "Angle", angle, 1.0..=89.0),
                            ChamferKind::EqualDistance => {}
                        }
                        ed.check(ui, flip, "Flip direction");
                        if refs_line(&mut ed, ui, "edges", edges.len(), !p.edges.is_empty()) {
                            *edges = p.edges.clone();
                        }
                    }
                    FeatureKind::Shell {
                        faces,
                        thickness,
                        outward,
                    } => {
                        ed.length(ui, "Thickness", thickness, 0.001);
                        ed.check(ui, outward, "Shell outward");
                        if refs_line(&mut ed, ui, "faces removed", faces.len(), !p.faces.is_empty()) {
                            *faces = p.faces.clone();
                        }
                    }
                    FeatureKind::Hole(hole) => {
                        ui.label(from(&hole.sketch));
                        egui::ComboBox::from_id_salt("hole_kind")
                            .selected_text(hole.kind.name())
                            .show_ui(ui, |ui| {
                                for k in HoleKind::ALL {
                                    ed.track(ui.selectable_value(&mut hole.kind, k, k.name()));
                                }
                            });
                        ui.horizontal(|ui| {
                            let before = hole.standard;
                            ed.track(ui.radio_value(&mut hole.standard, HoleStandard::Iso, tr("ISO")));
                            ed.track(ui.radio_value(&mut hole.standard, HoleStandard::Ansi, tr("ANSI Inch")));
                            if before != hole.standard {
                                hole.size = holes::table(hole.standard)[4].name.into();
                            }
                        });
                        egui::ComboBox::from_id_salt("hole_size")
                            .selected_text(hole.size.clone())
                            .show_ui(ui, |ui| {
                                for s in holes::table(hole.standard) {
                                    if ui.selectable_label(hole.size == s.name, s.name).clicked() {
                                        hole.size = s.name.into();
                                        ed.changed = true;
                                    }
                                }
                            });
                        let mut through = matches!(hole.end, End::ThroughAll);
                        ed.check(ui, &mut through, "Through All");
                        if through != matches!(hole.end, End::ThroughAll) {
                            hole.end = if through { End::ThroughAll } else { End::Blind(10.0) };
                        }
                        if let End::Blind(d) = &mut hole.end {
                            ed.length(ui, "Depth", d, 0.01);
                        }
                        if let Some(s) = holes::find(hole.standard, &hole.size) {
                            ui.weak(format!("Drill Ø{:.2} mm", s.drill(hole.kind)));
                            match hole.kind {
                                HoleKind::Counterbore => ui.weak(format!(
                                    "Counterbore Ø{:.2} × {:.2} mm",
                                    s.cbore_diameter, s.cbore_depth
                                )),
                                HoleKind::Countersink => {
                                    ui.weak(format!("Countersink Ø{:.2} mm × {}°", s.csk_diameter, s.csk_angle))
                                }
                                _ => ui.label(""),
                            };
                        }
                        if let Some(t) = &thread {
                            ui.label(format!("Thread: {} (cosmetic)", t.designation));
                        }
                        ui.weak(tr(
                            "Holes go at the sketch's points; edit the sketch to move or add them.",
                        ));
                    }
                    FeatureKind::LinearPattern(lp) => {
                        seeds_editor(&mut ed, ui, h, id, &mut lp.seeds);
                        ui.label(RichText::new(tr("Direction 1")).strong());
                        axis_editor(&mut ed, ui, h, &mut lp.dir1.axis, &p, "Along");
                        ed.length(ui, "Spacing", &mut lp.dir1.spacing, 0.001);
                        ed.count(ui, "Instances", &mut lp.dir1.count);
                        ed.check(ui, &mut lp.dir1.reverse, "Reverse");
                        let mut two = lp.dir2.is_some();
                        ed.check(ui, &mut two, "Direction 2");
                        if two != lp.dir2.is_some() {
                            lp.dir2 = two.then_some(PatternDir {
                                axis: AxisRef::Std(1),
                                spacing: 20.0,
                                count: 2,
                                reverse: false,
                            });
                        }
                        if let Some(d) = &mut lp.dir2 {
                            axis_editor(&mut ed, ui, h, &mut d.axis, &p, "Along");
                            ed.length(ui, "Spacing", &mut d.spacing, 0.001);
                            ed.count(ui, "Instances", &mut d.count);
                            ed.check(ui, &mut d.reverse, "Reverse");
                        }
                        let text = lp
                            .skip
                            .iter()
                            .map(|(i, j)| format!("{},{}", i + 1, j + 1))
                            .collect::<Vec<_>>()
                            .join("; ");
                        ui.label(tr("Instances to skip (row,column; …)"));
                        if let Some(text) = list_field(ui, text) {
                            lp.skip = parse_list(&text)
                                .into_iter()
                                .filter(|v| v[0] >= 1)
                                .map(|v| (v[0] - 1, v.get(1).copied().unwrap_or(1).saturating_sub(1)))
                                .collect();
                            ed.changed = true;
                        }
                    }
                    FeatureKind::CircularPattern(cp) => {
                        seeds_editor(&mut ed, ui, h, id, &mut cp.seeds);
                        axis_editor(&mut ed, ui, h, &mut cp.axis, &p, "Axis");
                        ed.count(ui, "Instances", &mut cp.count);
                        ed.check(ui, &mut cp.equal, "Equal spacing");
                        ed.angle(
                            ui,
                            if cp.equal { "Total angle" } else { "Angle between" },
                            &mut cp.angle,
                            0.1..=360.0,
                        );
                        ed.check(ui, &mut cp.reverse, "Reverse");
                        let text = cp
                            .skip
                            .iter()
                            .map(|k| (k + 1).to_string())
                            .collect::<Vec<_>>()
                            .join(", ");
                        ui.label(tr("Instances to skip (1 is the seed)"));
                        if let Some(text) = list_field(ui, text) {
                            cp.skip = parse_list(&text.replace(',', ";"))
                                .into_iter()
                                .filter(|v| v[0] >= 2)
                                .map(|v| v[0] - 1)
                                .collect();
                            ed.changed = true;
                        }
                    }
                    FeatureKind::Mirror(m) => {
                        seeds_editor(&mut ed, ui, h, id, &mut m.seeds);
                        plane_editor(&mut ed, ui, h, &mut m.plane, &p, "Mirror face/plane");
                        if m.seeds == Seeds::Bodies {
                            ed.check(ui, &mut m.merge, "Merge solids");
                        }
                    }
                    FeatureKind::RefPlane(def) => match def {
                        RefPlaneDef::Offset { base, distance, flip } => {
                            plane_editor(&mut ed, ui, h, base, &p, "Offset from");
                            ui.horizontal(|ui| {
                                ui.label(tr("Distance"));
                                ed.track(ui.add(length(distance).speed(0.2)));
                            });
                            ed.check(ui, flip, "Flip normal");
                        }
                        RefPlaneDef::Angle { base, axis, angle } => {
                            plane_editor(&mut ed, ui, h, base, &p, "Base");
                            axis_editor(&mut ed, ui, h, axis, &p, "Through");
                            ed.angle(ui, "Angle", angle, -360.0..=360.0);
                        }
                        RefPlaneDef::ThreePoint(_) => {
                            ui.label(tr("Through three points"));
                        }
                        RefPlaneDef::Mid(a, b) => {
                            plane_editor(&mut ed, ui, h, a, &p, "First");
                            plane_editor(&mut ed, ui, h, b, &p, "Second");
                        }
                    },
                    FeatureKind::RefAxis(def) => {
                        ui.label(match def {
                            RefAxisDef::TwoPoints(..) => "Through two points",
                            RefAxisDef::Edge(_) => "Along an edge",
                            RefAxisDef::Cylinder(_) => "Axis of a cylindrical face",
                            RefAxisDef::TwoPlanes(..) => "Where two planes meet",
                        });
                    }
                    FeatureKind::RefPoint(def) => match def {
                        RefPointDef::Coords(c) => {
                            for (i, n) in ["X", "Y", "Z"].iter().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.label(*n);
                                    ed.track(ui.add(length(&mut c[i]).speed(0.2)));
                                });
                            }
                        }
                        RefPointDef::Vertex(_) => {
                            ui.label(tr("At a vertex"));
                        }
                        RefPointDef::FaceCenter(_) => {
                            ui.label(tr("At the center of a face"));
                        }
                        RefPointDef::ArcCenter(_) => {
                            ui.label(tr("At the center of an arc"));
                        }
                    },
                    FeatureKind::CoordSys(c) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(match &c.origin {
                                PointRef::Origin => "Origin: part origin".to_string(),
                                PointRef::Vertex(_) => "Origin: a vertex".to_string(),
                                PointRef::Feature(id) => {
                                    format!("Origin: {}", h.get(*id).map_or("?", |f| f.name.as_str()))
                                }
                            });
                            if ed.button(ui, "Use selection", p.point.is_some()) {
                                c.origin = p.point.clone().unwrap().0;
                            }
                        });
                        let mut x = c.x.clone().unwrap_or(AxisRef::Std(0));
                        let mut z = c.z.clone().unwrap_or(AxisRef::Std(2));
                        axis_editor(&mut ed, ui, h, &mut x, &p, "X");
                        axis_editor(&mut ed, ui, h, &mut z, &p, "Z");
                        c.x = Some(x);
                        c.z = Some(z);
                    }
                    FeatureKind::Draft { neutral, faces, angle } => {
                        ed.angle(ui, "Draft angle", angle, -60.0..=60.0);
                        plane_editor(&mut ed, ui, h, neutral, &p, "Neutral plane");
                        if refs_line(&mut ed, ui, "faces to draft", faces.len(), !p.faces.is_empty()) {
                            *faces = p.faces.clone();
                        }
                    }
                    FeatureKind::Rib {
                        sketch,
                        thickness,
                        both_sides,
                        flip,
                    } => {
                        ui.label(from(sketch));
                        ed.length(ui, "Thickness", thickness, 0.001);
                        ed.check(ui, both_sides, "Both sides of the sketch plane");
                        ed.check(ui, flip, "Flip material side");
                        ui.weak(
                            "The rib grows from the line to the nearest wall and stops at the part's bounding box.",
                        );
                    }
                    other => {
                        let rim = app.doc.built().rims.contains(&id);
                        crate::ui::advanced::editor(&mut ed, ui, h, id, other, &p, rim);
                    }
                }
            });
        });

    if close {
        app.selected = None;
    }
    if edit_sketch {
        app.edit_sketch(id);
    }
    if let Some((param, value)) = sketch_dim {
        app.doc.edit_merging(ed.dragging.then(|| key(id, param)), |h| {
            if let Some(FeatureKind::Sketch { sketch, .. }) = h.get_mut(id).map(|f| &mut f.kind) {
                sketch.set_dimension(param, value);
            }
        });
    }
    if ed.changed {
        // Try on a copy first so a refused pick leaves no undo step behind.
        match app.doc.history().clone().replace(id, kind.clone()) {
            Ok(()) => {
                let merge = ed.dragging.then(|| key(id, 0xFFFF));
                let _ = app.doc.edit_merging(merge, |h| h.replace(id, kind));
                // The status bar may still show the error this edit fixed.
                app.status = app.doc.errors().get(&id).cloned().unwrap_or_else(|| "Ready".into());
            }
            Err(e) => app.status = e.to_string(),
        }
    }
    if ed.drag_ended {
        app.doc.end_merge();
    }
}

pub(crate) fn seeds_editor(ed: &mut Ed, ui: &mut egui::Ui, h: &History, me: FeatureId, seeds: &mut Seeds) {
    let mut bodies = *seeds == Seeds::Bodies;
    ed.check(ui, &mut bodies, "Bodies (every body so far)");
    if bodies != (*seeds == Seeds::Bodies) {
        *seeds = if bodies {
            Seeds::Bodies
        } else {
            Seeds::Features(Vec::new())
        };
    }
    if let Seeds::Features(list) = seeds {
        ui.label(tr("Features to repeat:"));
        features_editor(ed, ui, h, me, list);
    }
}

/// Ticks for the solid features above `me`.
fn features_editor(ed: &mut Ed, ui: &mut egui::Ui, h: &History, me: FeatureId, list: &mut Vec<FeatureId>) {
    for (id, f) in h.iter().take_while(|(id, _)| *id != me) {
        let solid = matches!(
            f.kind,
            FeatureKind::Extrude(_)
                | FeatureKind::Revolve(_)
                | FeatureKind::Hole(_)
                | FeatureKind::Fillet { .. }
                | FeatureKind::Chamfer { .. }
                | FeatureKind::Rib { .. }
                | FeatureKind::Sweep(_)
                | FeatureKind::Loft(_)
                | FeatureKind::VariableFillet { .. }
                | FeatureKind::FaceFillet { .. }
                | FeatureKind::FullRound { .. }
                | FeatureKind::Dome { .. }
                | FeatureKind::Wrap { .. }
        );
        if !solid && !list.contains(&id) {
            continue;
        }
        let mut on = list.contains(&id);
        if ed.track(ui.checkbox(&mut on, &f.name)).changed() {
            if on {
                list.push(id);
            } else {
                list.retain(|x| *x != id);
            }
        }
    }
}
fn sketch_panel(s: &mut SketchSession, ui: &mut egui::Ui) {
    ui.heading(trf("Sketch on {}", &[&s.plane_name]));
    let (text, color) = s.status_text();
    ui.colored_label(color, RichText::new(text).strong());
    ui.separator();

    ui.label(RichText::new(s.tool.label()).strong());
    tool_options(s, ui);
    if let Some(msg) = &s.message {
        ui.colored_label(Color32::from_rgb(200, 40, 40), msg);
    }
    ui.separator();

    if s.analysis.status == Status::OverDefined {
        ui.colored_label(
            Color32::from_rgb(200, 40, 40),
            "Some relations conflict or repeat each other.",
        );
        if ui.button(tr("Diagnose")).clicked() {
            s.run_diagnosis();
        }
        if let Some(fixes) = s.diagnosis.clone() {
            if fixes.is_empty() {
                ui.label(tr(
                    "No single relation fixes it; delete relations until the sketch turns black or blue.",
                ));
            } else {
                ui.label(tr("Deleting any one of these fixes it:"));
                for i in fixes {
                    ui.horizontal(|ui| {
                        if ui.small_button(tr("Delete")).clicked() {
                            s.remove_relation(i);
                        }
                        ui.label(s.describe_relation(i));
                    });
                }
            }
        }
        ui.separator();
    }

    if s.selection.is_empty() {
        ui.weak(tr("Select sketch geometry to see and add relations."));
        return;
    }
    ui.label(RichText::new(tr("Selected")).strong());
    for item in s.selection.clone() {
        ui.label(format!("• {}", s.describe(item)));
    }
    let text = s.selection.iter().find_map(|it| match *it {
        Item::Point(p) => s.sketch.text_at(p),
        _ => None,
    });
    if let Some(i) = text {
        text_editor(s, ui, i);
    }
    let entities: Vec<_> = s
        .selection
        .iter()
        .filter_map(|i| match *i {
            Item::Entity(e) => Some(e),
            _ => None,
        })
        .collect();
    if !entities.is_empty() {
        let mut construction = entities.iter().all(|&e| s.sketch.entity(e).construction);
        if ui.checkbox(&mut construction, tr("For construction")).changed() {
            s.set_construction(construction);
        }
    }
    if let [Item::Constraint(i)] = s.selection[..] {
        if let Some(v) = s.sketch.constraints()[i].dimension() {
            ui.horizontal(|ui| {
                ui.label(fmt_value(&s.sketch.constraints()[i], v));
                if ui.button(tr("Edit value")).clicked() {
                    s.start_editing(i);
                }
            });
        }
    }

    let existing = s.relations_of_selection();
    if !existing.is_empty() {
        ui.separator();
        ui.label(RichText::new(tr("Existing relations")).strong());
        for i in existing {
            ui.horizontal(|ui| {
                if ui.small_button("✖").on_hover_text(tr("Delete relation")).clicked() {
                    s.remove_relation(i);
                }
                let over = s.analysis.over_constraints.get(i).copied().unwrap_or(false);
                let text = RichText::new(s.describe_relation(i));
                ui.label(if over {
                    text.color(Color32::from_rgb(200, 40, 40))
                } else {
                    text
                });
            });
        }
    }
    let candidates = s.sketch.relation_candidates(&s.selection);
    if !candidates.is_empty() {
        ui.separator();
        ui.label(RichText::new(tr("Add relations")).strong());
        ui.horizontal_wrapped(|ui| {
            for c in candidates {
                if ui.button(c.name()).clicked() {
                    s.add_relation(c);
                }
            }
        });
    }
    ui.separator();
    if ui.button(tr("Delete selected")).clicked() {
        s.delete_selection();
    }
}

/// A font picked from the installed ones; `None` while unchanged.
fn font_combo(ui: &mut egui::Ui, current: &str) -> Option<String> {
    let mut picked = None;
    // An id from the combo's place in the panel: CodeQL takes a literal id "salt" for cryptography.
    egui::ComboBox::from_id_salt(ui.next_auto_id())
        .selected_text(current)
        .height(360.0)
        .show_ui(ui, |ui| {
            for f in text::system_fonts() {
                if ui.selectable_label(f.name == current, &f.name).clicked() && f.name != current {
                    picked = Some(f.name.clone());
                }
            }
        });
    picked
}

/// Text in the sketch: the words, font, height, direction and the curve it follows.
fn text_editor(s: &mut SketchSession, ui: &mut egui::Ui, i: usize) {
    ui.separator();
    ui.label(RichText::new(tr("Text")).strong());
    let t = s.sketch.texts()[i].clone();
    let mut words = t.text.clone();
    let r = ui.add(egui::TextEdit::singleline(&mut words).desired_width(f32::INFINITY));
    if r.gained_focus() {
        s.checkpoint();
    }
    if r.changed() {
        s.set_text(i, &words, &t.font);
    }
    ui.horizontal(|ui| {
        ui.label(tr("Font"));
        if let Some(f) = font_combo(ui, &t.font) {
            s.checkpoint();
            s.set_text(i, &words, &f);
        }
    });
    // A drag is one undo step: the checkpoint is taken when it starts.
    let edit = |s: &mut SketchSession, r: &egui::Response| {
        if r.drag_started() || (r.changed() && !r.dragged()) {
            s.checkpoint();
        }
        r.changed()
    };
    ui.horizontal(|ui| {
        ui.label(tr("Height"));
        let mut h = t.height;
        let r = ui.add(length(&mut h).speed(0.1).range(0.1..=10_000.0));
        if edit(s, &r) {
            s.sketch.text_mut(i).height = h;
            s.refresh();
        }
    });
    match t.curve {
        Some(e) => {
            ui.label(trf("Along {}", &[&s.describe(Item::Entity(e))]));
            ui.horizontal(|ui| {
                let mut flip = t.flip;
                if ui.checkbox(&mut flip, tr("Flip side")).changed() {
                    s.checkpoint();
                    s.sketch.text_mut(i).flip = flip;
                    s.refresh();
                }
                if ui.button(tr("Straight")).clicked() {
                    s.set_text_curve(i, None);
                }
            });
        }
        None => {
            ui.horizontal(|ui| {
                ui.label(tr("Angle"));
                let mut deg = t.angle.to_degrees();
                let r = ui.add(number(&mut deg).speed(1.0).suffix("°"));
                if edit(s, &r) {
                    s.sketch.text_mut(i).angle = deg.to_radians();
                    s.refresh();
                }
            });
            let curve = s.selection.iter().find_map(|it| match *it {
                Item::Entity(e) => Some(e),
                _ => None,
            });
            match curve {
                Some(e) => {
                    if ui.button(tr("Along the selected curve")).clicked() {
                        s.set_text_curve(i, Some(e));
                    }
                }
                None => {
                    if ui
                        .button(tr("Pick a curve…"))
                        .on_hover_text(tr("Then click a line, arc, circle or spline to put the text on it"))
                        .clicked()
                    {
                        s.text_curve_pick = Some(i);
                        s.message = Some(tr("Click the curve for the text (Esc cancels)").into());
                    }
                }
            }
        }
    }
    ui.weak(tr("Drag the text, or dimension its start point, to place it. Emboss it with Extruded Boss, deboss it with Extruded Cut."));
}

fn tool_options(s: &mut SketchSession, ui: &mut egui::Ui) {
    let o = &mut s.opts;
    match s.tool {
        Tool::Text => {
            ui.add(egui::TextEdit::singleline(&mut o.text).desired_width(f32::INFINITY));
            ui.horizontal(|ui| {
                ui.label(tr("Font"));
                let current = if o.font.is_empty() {
                    text::default_font()
                } else {
                    o.font.as_str()
                };
                if let Some(f) = font_combo(ui, current) {
                    o.font = f;
                }
            });
            ui.horizontal(|ui| {
                ui.label(tr("Height"));
                ui.add(length(&mut o.text_height).speed(0.1).range(0.1..=10_000.0));
            });
        }
        Tool::Circle => {
            let mut typed = o.radius.is_some();
            ui.horizontal(|ui| {
                ui.checkbox(&mut typed, tr("Radius"));
                let mut r = o.radius.unwrap_or(10.0);
                if ui
                    .add_enabled(typed, length(&mut r).speed(0.1).range(0.001..=10_000.0))
                    .changed()
                    || typed
                {
                    o.radius = typed.then_some(r);
                }
                if !typed {
                    o.radius = None;
                }
            });
        }
        Tool::Polygon => {
            ui.horizontal(|ui| {
                ui.label(tr("Sides"));
                ui.add(egui::DragValue::new(&mut o.polygon_sides).range(3..=40));
            });
            ui.radio_value(&mut o.inscribed, true, tr("Inscribed circle (click a vertex)"));
            ui.radio_value(
                &mut o.inscribed,
                false,
                tr("Circumscribed circle (click an edge midpoint)"),
            );
        }
        Tool::Fillet => {
            ui.horizontal(|ui| {
                ui.label(tr("Radius"));
                ui.add(length(&mut o.fillet_radius).speed(0.1).range(0.001..=10_000.0));
            });
        }
        Tool::Chamfer => {
            ui.radio_value(&mut o.chamfer_angle_mode, false, tr("Distance-distance"));
            ui.radio_value(&mut o.chamfer_angle_mode, true, tr("Angle-distance"));
            ui.horizontal(|ui| {
                ui.label(tr("Distance"));
                ui.add(length(&mut o.chamfer_d1).speed(0.1).range(0.001..=10_000.0));
            });
            ui.horizontal(|ui| {
                if o.chamfer_angle_mode {
                    ui.label(tr("Angle"));
                    ui.add(
                        egui::DragValue::new(&mut o.chamfer_angle)
                            .speed(0.5)
                            .range(1.0..=179.0)
                            .suffix("°"),
                    );
                } else {
                    ui.label(tr("Distance 2"));
                    ui.add(length(&mut o.chamfer_d2).speed(0.1).range(0.001..=10_000.0));
                }
            });
        }
        Tool::Offset => {
            ui.horizontal(|ui| {
                ui.label(tr("Distance"));
                ui.add(length(&mut o.offset).speed(0.1).range(0.001..=10_000.0));
            });
            ui.checkbox(&mut o.offset_reverse, tr("Reverse"));
        }
        Tool::LinearPattern => {
            ui.horizontal(|ui| {
                ui.label(tr("Instances"));
                ui.add(egui::DragValue::new(&mut o.pattern_count).range(2..=200));
            });
            ui.horizontal(|ui| {
                ui.label(tr("Spacing"));
                ui.add(length(&mut o.pattern_spacing).speed(0.1));
            });
            ui.horizontal(|ui| {
                ui.label(tr("Direction"));
                ui.add(egui::DragValue::new(&mut o.pattern_angle).speed(1.0).suffix("°"));
            });
        }
        Tool::CircularPattern => {
            ui.horizontal(|ui| {
                ui.label(tr("Instances"));
                ui.add(egui::DragValue::new(&mut o.circular_count).range(2..=200));
            });
            ui.horizontal(|ui| {
                ui.label(tr("Total angle"));
                ui.add(
                    egui::DragValue::new(&mut o.circular_total)
                        .speed(1.0)
                        .range(1.0..=360.0)
                        .suffix("°"),
                );
            });
        }
        _ => {}
    }
    ui.weak(s.tool.hint());
    if s.tool.uses_selection() {
        let ready = !s.selection.is_empty();
        if ui.add_enabled(ready, egui::Button::new(tr("Apply"))).clicked() {
            s.apply_selection_tool();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ctx: &egui::Context, events: Vec<egui::Event>, current: &str) -> Option<String> {
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut out = None;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| out = list_field(ui, current.to_owned()));
        });
        out
    }

    /// Clicks into the field, which is the first thing in the panel.
    fn focus(ctx: &egui::Context, current: &str) {
        let pos = egui::pos2(20.0, 15.0);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(ctx, vec![], current);
        frame(ctx, vec![egui::Event::PointerMoved(pos), button(true)], current);
        frame(ctx, vec![button(false)], current);
    }

    const ENTER: egui::Event = egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };

    #[test]
    fn typing_in_a_list_field_survives_until_focus_leaves() {
        let ctx = egui::Context::default();
        focus(&ctx, "");
        // The value behind the field is rebuilt as "" on every frame.
        assert_eq!(frame(&ctx, vec![egui::Event::Text("2".into())], ""), None);
        assert_eq!(frame(&ctx, vec![egui::Event::Text(",3".into())], ""), None);
        assert_eq!(frame(&ctx, vec![ENTER], ""), Some("2,3".to_owned()));
    }

    #[test]
    fn leaving_a_list_field_unchanged_reports_nothing() {
        let ctx = egui::Context::default();
        focus(&ctx, "2,3");
        assert_eq!(frame(&ctx, vec![ENTER], "2,3"), None);
    }
}
