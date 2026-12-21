// A 40 x 20 x 10 block with an 8 mm hole through the middle.
let p = new_part("block");
let s = p.sketch_rect("top", 40.0, 20.0);
p.extrude(s, 10.0);
let hole = p.sketch_circle("top", 20.0, 10.0, 4.0);
p.cut(hole, 10.0);
print(`volume ${p.volume()} mm3`);
