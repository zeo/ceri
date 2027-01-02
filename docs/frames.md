# Frames

How the engine makes a frame, what it carries from one frame to the next, and how to see where the time goes.

## What a frame does

The engine thread runs a frame in four steps. The names in brackets are the profiler's phases.

1. The page's timers and animation frame callbacks run (`script: tick`, with `script: callback` for each one), then audio, then the resize and intersection observers (`script: observers`), which measure the page and so may lay it out. After every input the engine also looks for transitions and animations to start (`frame: motion`).
2. Layout works out every box (`frame: layout`, `layout`). Style is part of it: the cascade matches rules to an element (`style: cascade`), the computed style applies them (`style: compute`), and one pass resolves custom properties (`style: custom properties`). Flex and grid containers (`layout: flex`, `layout: grid`) ask their items for intrinsic widths (`layout: intrinsic width`) and lay them out (`layout: element`).
3. Paint compares the new layout with the one on the canvas (`paint: damage`) and repaints the areas that differ (`paint: repaint`, `paint: document`). A first frame, or one whose size changed, paints everything (`paint: whole frame`). Shapes, borders, shadows, text, images and SVG scenes have phases of their own.
4. The window uploads the boxes that changed to its frame texture and presents.

Frames come as often as the display refreshes: the window tells the engine its monitor's refresh rate, and animation frames, anything in motion and the frame slots follow it, in whole milliseconds no longer than the display's interval (8 ms at 120 Hz, 16 ms until a window says otherwise). A hidden or minimised window gets no frames at all: `document.visibilityState` turns `hidden`, `visibilitychange` fires, animation frame callbacks wait, and timers, workers and media go on.

A frame that changes nothing costs a comparison of keys: the layout of an unchanged document under an unchanged state is the same `Rc` as before, and the canvas is handed out again.

## What is kept between frames

Most frames change little: a playhead moves, a counter ticks, the pointer crosses a button. Everything below exists so that the cost of a frame follows what changed and not the size of the page.

| Kept | Stands until |
| --- | --- |
| The cascade of each element and generated box | An element is added, removed or moved, or any attribute but `style` changes its value (the document's selector version); setting an attribute or a class to what it already is reaches observers and nothing else. The color scheme, reduced motion, the top layer or a forced pseudo-class changes. A media query that answers otherwise drops the cascades its rules name, and everything where those are most of the rules. The element's own `style` text changes, which drops that one cascade. A query container that comes out at another size drops the cascades that asked a container query, a custom element being set up drops those a `:defined` selector reaches, and a control being ticked, typed in, switched on or off, focused or pressed those that a selector asking for it reaches; where a shadow tree's sheet asks for these, all in the host go. |
| The computed style of each cascade, under the parent values it inherits | The fonts or their web faces or the device scale change, an interned value gives way to a newer one, or about a thousand other styles were worked out since it was last asked for. One that took the size of the viewport to work out, as with `vmin`, stands for that size. A style that reads an attribute, an animation, a transition or a moving custom property is worked out every time. |
| Boxes and intrinsic widths | Anything in the node's subtree is written, or an ancestor itself is. An ordinary element that only gains or loses children is not such an ancestor: the children it had are reached where a sibling or counting selector fits them. Nor is one whose class, role, `data-` or `aria-` attribute changes: that reaches the elements a selector with that name styles, where the rest of the selector fits what the element is and is in. The sheet, the fonts or their web faces, the device scale, or any part of the style state but the clock and the viewport changes; a loaded image, an animation that starts or ends, a resized query container, a custom element being set up, what is done to a control and a move of the pointer reach only the elements they are about. What read the size of the viewport, through a length such as `vw` or a fixed box placed in it, and the rows of a table stand for one size of it. A box that sampled an animation or a transition lasts one layout. A box that met a float from outside it is laid out each time; one that did not, and the floats it placed, stand while the floats before it end above what it asked about. |
| The custom properties of the last two passes over each document | The sheets or the state they read change, other than resized query containers, custom elements being set up and what is done to controls, which count as writes to what they reach. A write works them out again for the elements it can reach, in shadow trees as outside them. |
| The canvas | Never thrown away while the size holds: damaged areas are repainted over it. While the window still holds the last frame, the next one is painted over the frame before it, which first catches up on the areas it missed, so no frame is copied. |
| A scrolled frame | A scroll by whole device pixels moves the pixels and repaints what came into view. |
| What a scroller keeps in view | While something above it changes its height, the scroller follows what shows in it to the fraction of a pixel, so that stays on the pixels it is on. Only what changed is painted, and a scroll meanwhile moves the rest. |
| What a box in motion looks like | Anything in it is drawn otherwise, or its scale changes by more than a tenth up or a quarter down. This is for boxes with a running animation or transition of a transform, or with `will-change: transform`, as long as they have no filter. A layer holds the tiles of 128 pixels that show, and draws more of them only as they come into view. 512 boxes and 96 MB in all, the ones not drawn for the longest dropped first. |
| The picture of an iframe | Something in it changes while it is in view. One out of view keeps its last picture and is painted when it comes back. |
| Rasters of SVG scenes that are slow to draw | The scene, the scale or the subpixel offset changes. Six million pixels in all, oldest dropped first. |

A change of the hovered element is narrower than the rest of the state. Only the elements on one of the two ancestor chains and not the other change whether they are hovered, and a rule can follow that only through a `:hover` compound one of them fits. The cascades and boxes of those subtrees are dropped, with the chain above each for the boxes. A sheet with `:hover` inside `:not()`, `:is()`, `:where()` or `:has()` drops everything on a hover change.

Some things one part of a page tells another need more than the change stamps:

- A sheet that uses `:empty` or an attribute selector on `style` reads what changes without moving the selector version. After such a write, the elements those selectors can style are dropped along with the written one.
- A write inside a shadow tree is reported to its host, and to what holds it. A tree's own sheets say what a write in it restyles, and what a change of the host or of a slotted element does. A restyled slot takes the children it shows with it, and an element whose box changes loses the boxes of the slot that shows it as well. The whole host goes when its sheets change, when a slot comes, goes or is renamed, and when a control's state changes that a sheet in a shadow tree asks for. Cascades in shadow trees also go when an answer of their media queries changes. All of them go on every write while a sheet asks a container's style, or what is around the host in more than its place among its siblings.
- A kept box remembers the query containers inside it and writes their sizes down again when it is taken. A container that comes out at another size drops the boxes in it.
- CSS counters and quotes are counted before the boxes are laid out, and an element whose numbers changed loses its box.
- A scroll-driven animation needs a second pass, which lays out again only the boxes such an animation moves. Where nothing scrolls, the animation has no effect and there is no second pass.

Kept boxes hold their whole subtree, so only what recent work used stays: the boxes beside the chain that changed, and not the ones inside them. An answer goes once two layouts that worked something out have not asked for it; layouts that find nothing changed, as a frame's does after a script has measured, age nothing. What a kept box looks like once moved to its place on the page, or scrolled, is kept as well, for as long as the box is. The engine thread drops the kept layout answers and the second canvas one second after the last frame.

## Measuring

The command line runs frames without a window. `--frames` advances the clock 16 ms a frame, lays out and paints; `--profile` adds the phase table.

```powershell
cargo run --release -p ceri-engine -- --input page.html --asset-root . --url https://app.ceri.invalid/page.html --width 1920 --height 1080 --scale 2 --frames 60 --profile
```

```
60 frames: 4.45 ms median, 6.19 ms mean, 98.21 ms worst, 225 fps at the median
per frame: script 0.40 ms, layout 1.96 ms, paint 2.06 ms
phase                          self ms  total ms     calls
layout: flex                     0.668     3.400      29.6
style: compute                   0.450     0.460      94.2
...
```

Each line is a phase: milliseconds per frame of its own, milliseconds with what it called, and calls per frame. The worst frame is the first, which paints everything.

`--sweep X,Y:X,Y` moves the pointer along a line, one step a frame, to time hover changes under an animation. `--output` writes the last frame, so two builds can be compared byte for byte.

A running app answers the same questions over devtools. Build it with `.devtools(true)`, start it with `--remote-debugging-port=9336`, and send the page target:

```json
{"id": 1, "method": "Performance.enable"}
{"id": 2, "method": "Performance.getMetrics"}
```

`Performance.enable` starts collecting, and each `Performance.getMetrics` returns the totals since then: `LayoutCount`, `LayoutDuration`, `RecalcStyleCount`, `RecalcStyleDuration` and `ScriptDuration` in the units Chromium uses (counts and seconds), then three metrics for every phase, such as `paint: shadow self`, `paint: shadow total` and `paint: shadow calls`. The frames painted are `frame: paint calls`; divide by it for a per-frame figure. `Performance.disable` stops collecting and forgets the totals.

A new phase is one line where the work starts:

```rust
let _profile = crate::profile::scope("paint: shadow");
```

A scope costs one thread-local read while profiling is off.

Four phases take no time and only count, to say whether a slow frame lost what it kept: `kept: answer taken` (a box or width taken from an earlier layout), `kept: answer written since` (one that was there but whose node or an ancestor had been written), `kept: all answers dropped` and `kept: all cascades dropped` (something global changed). A page that plays or animates should show the last two at zero and the first far above `layout: element`, the boxes laid out afresh.

## Checking

Everything kept is checked against working it out again.

- The `recheck` feature recomputes every cascade, box and intrinsic width taken from an earlier layout and panics where one differs. The tests run with it; an app does not.

  ```powershell
  cargo test -p ceri-engine --all-targets --features "windowed native-http recheck"
  ```

- `a_layout_that_keeps_answers_matches_one_from_nothing_after_any_write` in `layout.rs` makes 600 seeded writes (inline styles, classes, text, inserts, removals, hover, `hidden`) with a running animation, and after each compares the layout that reuses answers with one that takes nothing from before.
- `a_frame_painted_over_an_earlier_one_matches_a_whole_paint_after_any_change` in `navigation.rs` does the same for paint, with pointer moves and scrolls, holding the previous frame through every paint as a window does.
- `shapes_fill_by_runs_as_they_do_pixel_by_pixel` and `shadows_fill_by_rows_as_they_do_pixel_by_pixel` in `paint.rs` hold the span fills and the row-wise shadow blur to plain per-pixel versions, byte for byte.

A debug build recomputes nothing unless `recheck` is on. Layout and paint go one call deeper per level of the tree and a debug build's calls are large, so the engine's threads reserve a 64 MB stack (`ENGINE_STACK`).

## Numbers

Measured on 2026-11-20 on a Ryzen 7 7800X3D, one thread, release build, 3840 by 2160 device pixels (1920 by 1080 at scale 2). The page is a video editor screen of about 1,500 elements during playback: every frame moves the playheads, rewrites the time readout and one button label.

| | Before | After |
| --- | --- | --- |
| Frame, median | 28 ms | 4.5 ms |
| of which layout | 11.5 ms | 2.0 ms |
| of which paint | 12 ms | 2.1 ms |
| Same, reading a `getBoundingClientRect()` every frame | | 5.1 ms |
| Same, with the pointer sweeping the window | | 7.0 ms |
| First frame (script, layout, paint of everything) | about 270 ms | about 100 ms |
| Paint of everything alone | 184 ms | 85 ms |

A paint of everything is still what a window resize pays at each step. In this measurement that was fill work on one thread: SVG scenes 24 ms on their first draw, opaque fills 17 ms, shadows 16 ms, gradients 8 ms, text 6 ms. Since then the rows of large fills, gradients, pictures, layers and blurs are shared among up to six threads, half of those the processor has (`threads.rs`).
