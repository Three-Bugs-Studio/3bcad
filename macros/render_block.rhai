// A block, rendered: 400 x 300 pixels, 64 samples per pixel.
let p = new_part("block");
let s = p.sketch_rect("top", 40.0, 20.0);
p.extrude(s, 10.0);
p.render_png("block.png", 400, 300, 64);
