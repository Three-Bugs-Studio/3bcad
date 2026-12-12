# Sheet metal

The sheet metal commands are on the **Features** tab.

| Command | Select first | What it makes |
| --- | --- | --- |
| **Base Flange** | a sketch with a closed outline | A sheet as thick as **Thickness**. It sets the **Bend radius** (inside) and **K-factor** of the part. |
| **Base Flange** again | a sketch sharing a whole edge with the sheet | A tab, as thick as its own **Thickness** (use the sheet's). |
| **Edge Flange** | a straight sheet edge | A bend and a wall along the whole edge, turning towards the face the edge belongs to. |
| **Sketched Bend** | a sketch with one line, then Ctrl+click its face | Bends the sheet along the line, towards that face. **Move the other side** turns the other half. |
| **Flat Pattern DXF** | nothing | The unfolded sheet: cuts on layer 0, bend centre lines on layer BEND. |

## Bend allowance

A bend of angle A (radians) uses A × (R + K × T) of flat material, with inside radius R, thickness T and
K-factor K. 0.44 suits air-bent mild steel; ask your shop for theirs, or bend a test strip.

## Limits

- Edge flanges run the whole edge. There is no corner relief.
- Sketched bends must be made before holes or slots are cut into the sheet, and the line must cross the
  sheet once. Holes added afterwards are fine.
- Holes crossing a bend are not unfolded correctly, and the flat pattern is not checked for parts that overlap.
- There is no flattened view in the app; the flat pattern is exported as a DXF.
