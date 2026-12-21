// Five washers side by side: 12 mm across, 6 mm hole, 1 mm thick, a loop instead of five sketches.
let p = new_part("washers");
for i in 0..5 {
    let x = 20.0 * i;
    let ring = p.sketch_circle("top", x, 0.0, 6.0);
    p.extrude(ring, 1.0);
}
for i in 0..5 {
    let x = 20.0 * i;
    let hole = p.sketch_circle("top", x, 0.0, 3.0);
    p.cut(hole, 1.0);
}
