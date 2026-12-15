# Weldments and surfaces

The commands are on the **Features** tab.

## Weldments

| Command | Select first | What it makes |
| --- | --- | --- |
| **Weldment** | a sketch of straight lines | A member of the chosen **Profile** along each line, centred on it, mitred where two lines meet. |
| **Cut List** | nothing | A CSV: quantity, profile, long-point length and the cut angle at each end (0 is square). |

Profiles: square, rectangular and round tube, flat bar and equal angle.

Limits: one sketch per feature (no 3D sketches); tees and corners of three or more lines are left square;
angle and flat profiles cannot be turned.

## Surfaces

| Command | Select first | What it makes |
| --- | --- | --- |
| **Surface Extrude** | a sketch | Its curves swept square to the sketch. |
| **Surface Revolve** | a sketch with a centerline | Its curves turned about the centerline. |
| **Surface Loft** | two sketches | The ruled surface between them; both need the same number of segments. |
| **Planar Surface** | a sketch with a closed outline | The flat face inside it. |
| **Knit** | surfaces (Ctrl+click) | One surface, or a solid when they close up. |
| **Thicken** | an extruded, revolved or planar surface | A solid of the given thickness. |

Surfaces are shown in the viewport but are not bodies: they are not exported, measured or counted in mass
properties until knitted or thickened into a solid. Lofted and knitted surfaces cannot be thickened.
