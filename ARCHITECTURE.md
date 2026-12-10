# Architecture

Flowa is one Rust crate. `src/main.rs` handles the native entry point, codec registration, and settings. `src/cli.rs` defines command-line options with clap, validates theme and zoom values, and converts them into application launch options. The source folders distinguish application control, viewer state, GUI code, external work, settings, and general helpers. Each folder has a small `mod.rs` declaring its modules and exposing its entry types.

## Source layout

| Folder | Responsibility | Main files |
| --- | --- | --- |
| `app/` | Application construction and coordination | `application.rs`, `native.rs`, `command.rs`, `command_handler.rs`, `worker_results.rs`, `launch.rs` |
| `viewer/` | Viewing state and rules | `browser.rs`, `catalog.rs`, `formats.rs`, `image_session.rs`, `animation.rs`, `slideshow.rs`, `transform.rs`, `vector.rs` |
| `ui/` | Egui components, styling, input, and drawing | `viewer_ui.rs`, `canvas.rs`, `filmstrip.rs`, `toolbar.rs`, `inspector.rs`, `dialogs.rs`, `preferences.rs`, `keyboard.rs`, `theme.rs`, `style.rs`, `widgets.rs`, `icons.rs` |
| `ui/rendering/` | GPU textures, drawing geometry, and the color adjustment shader | `image_renderer.rs`, `image_texture.rs`, `adjusted.rs`, `icon_cache.rs`, `geometry.rs` |
| `services/` | Filesystem access, codecs, desktop integration, and background workers | `folder_scan.rs`, `image_decode/`, `image_loader/mod.rs`, `worker.rs`, `tiles.rs`, `thumbnails.rs`, `file_actions.rs`, `drag_out/` |
| `video/` | FFmpeg media ownership, decoding, playback workers, subtitles, and native GPU presentation | `session.rs`, `decoding/`, `playback/`, `presentation/`, `demux/`, `audio/`, `subtitles/`, `gpu/`, `ffmpeg/`, `ffi/`, `thumbnail.rs` |
| `settings/` | Configuration values and persistence | `model.rs`, `store.rs` |
| `utils/` | General helpers with no application, viewer, or UI dependencies | `format.rs`, `filename.rs`, `size.rs` |

`app/application.rs` defines `Flowa`, constructs its owned components, coordinates selection changes, and implements the eframe lifecycle. `app/command.rs` defines commands; `app/command_handler.rs` executes them. `app/worker_results.rs` coordinates background results that affect several owners.

`app/native.rs` creates the native window and configures graphics. The saved renderer preference applies at startup. Auto initializes Vulkan alone on Linux and Windows. If graphics initialization fails before the app is created, it retries OpenGL on Linux or DX12 on Windows. Other platforms use eframe's default selection in Auto. A specific renderer uses only that backend, and an explicit `WGPU_BACKEND` overrides the saved preference. Preferences → Performance offers platform-appropriate choices and shows the active renderer separately. Changes take effect after restarting the app.

Launch options remain owned by startup until the graphics context is ready, so a failed attempt cannot start image workers or consume those options. Errors after app creation do not trigger a restart.

`viewer/browser.rs` owns catalog entries, selection, sorting, and scan generations. It receives catalog data from the application; filesystem inspection and background scans run in `services/folder_scan.rs`. `viewer/image_session.rs` defines decoded image data and owns load generations, loading/errors, and the current image. `viewer/animation.rs` and `viewer/slideshow.rs` own the animation and slideshow clocks, which return repaint delays to the application and do not schedule UI work themselves. `viewer/formats.rs` is the one table of file formats: each extension's media kind and whether this build can open it. Folder scans store the kind on each catalog entry, so the rest of the app matches on `Entry::kind` instead of checking extensions. `viewer/transform.rs` contains reversible image-to-screen transforms.

`settings/model.rs` defines settings, appearance choices, defaults, and validation. `settings/store.rs` handles configuration paths, loading, saving, and change tracking. Color mapping and egui styling live in `ui/theme.rs`. `ui/style.rs` names the shared spacing, margins, radii, sizes, text sizes, and animation timing, and `ui/widgets.rs` holds the section cards, captions, hints, segmented controls, and fade-out helper built from them. Components use these instead of literal numbers.

`utils/format.rs` formats file sizes for the toolbar and inspector. `utils/filename.rs` validates portable filenames for both the rename dialog and file-action service. Image transforms stay in the viewer, and texture-quad drawing stays in `ui/rendering/geometry.rs`.

## UI composition and commands

`ViewerUi` in `ui/viewer_ui.rs` constructs the persistent UI components. Each component owns its state and receives temporary borrows of the data needed to draw a pass. Components do not store references to `Flowa` or to one another.

| Owner | Responsibility |
| --- | --- |
| `ImageCanvas` in `ui/canvas.rs` | View transforms, pointer interaction, canvas bounds, and welcome/loading/error displays |
| `ImageRenderer` in `ui/rendering/image_renderer.rs` | Preview texture, detailed tile cache, tile worker, upload limits, and painting |
| `Filmstrip` in `ui/filmstrip.rs` | Thumbnail worker, bounded thumbnail cache, virtualized layout, and selection scrolling |
| `PreferencesWindow` in `ui/preferences.rs` | Open state, selected tab, and editing settings |
| `Dialogs` in `ui/dialogs.rs` | Rename/trash confirmations and temporary notices |

Toolbar, status, context-menu, and inspector rendering remain functions with explicit inputs. They have no persistent application-owned state of their own. Whether the inspector is open lives in `ViewerUi` and is not saved, so each session starts with it closed unless `--info` is passed. `ui/keyboard.rs` translates key events into commands.

Components collect commands in a local vector; `Flowa` applies them after each panel releases its borrows, before drawing dependent panels. `Command` groups them by area into `FileCommand`, `BrowseCommand`, `ViewCommand`, `PlaybackCommand`, and `WindowCommand`, and `app/command_handler.rs` has one handler per area. Each `Action` in `ui/actions.rs` pairs a command with its label and shortcuts, and its `button`, `menu`, and `consume` helpers queue that command, so toolbar buttons, menus, and keys never restate it. Every input source uses the same handlers. Continuous canvas dragging and pointer zoom update the canvas's own view directly.

Rename/trash confirmations carry the path captured when the dialog opened. The command handler dispatches native work through the `services::file_actions::Task` channel; each task sets the busy status that its result clears. Opening the containing folder launches the file manager directly without waiting. UI commands are synchronous and do not use a separate message bus.

## Control icons

`ui/icons.rs` maps semantic control names to bundled [Lucide SVGs](assets/icons/lucide/README.md), retaining the button, tooltip, and accessibility helpers. The Flowa flower logo remains its own vector artwork: `assets/flowa.svg` is the desktop icon, and `assets/flowa-mark.svg` is the same flower without its backdrop, rendered through the icon cache so its center stays transparent. `ui/rendering/icon_cache.rs` rasterizes SVGs with the existing resvg dependency and stores the resulting textures in egui's context-owned cache.

Icon textures are keyed by glyph and physical pixel size. Monochrome SVGs become white premultiplied-alpha masks; the painter applies the current text, accent, or disabled color without rerasterizing. Bitmap rectangles align to device pixels. Cache lookup/insertion happens under egui's memory lock, while rasterization and texture upload happen after that lock is released.

The cache holds at most 64 entries and releases icons unused for 120 frames. Failed rasterizations are cached too. Assets are embedded at compile time and require no runtime file or network access. The pinned upstream revision and full ISC/MIT notices are stored under `assets/icons/lucide`; the license text is also available in Preferences → About → Icon licenses.

## Readability conventions

Separate logical steps with blank lines. Egui closures establish layout scopes and call focused helpers for panel contents, item painting, and input handling. Preserve the existing scope structure and widget order when extracting helpers, because egui uses them for IDs, focus, and layout.

The filmstrip separates viewport calculation, item interaction, thumbnail painting, captions, outlines, and worker requests. The canvas separates pointer gestures, image fitting, rendering, and its empty states. Dialog forms and notification rows have their own helpers. The application frame handler calls named update, drawing, and maintenance phases in execution order.

Modules declare how far they reach: `pub(crate) mod`, or a private `mod` with `pub(crate) use` re-exports. Items inside use plain `pub`, or `pub(super)` and `pub(in …)` to stay within a subsystem, and never repeat `pub(crate)`.

## Loading and ownership

Folder scanning runs outside the event loop and returns generation-tagged catalogs. The main decode worker serializes full-image decoding, drains queued requests to the latest requested image, and drops stale results. This avoids decoding every intermediate image during rapid navigation. The UI rejects any stale generation.

`services/image_loader/mod.rs` also preloads the next and previous images after a selection finishes loading. Hovering a thumbnail or navigation button puts that image ahead of queued neighbors. Selected loads have priority, and a click on an image being preloaded adopts the running decode. A codec call already in progress finishes before the worker handles another image.

The loader retains at most four decoded images in CPU memory, within a quarter of the configured image limit and at most 512 MiB. Header checks restrict speculative decoding to static JPEG, PNG, WebP, BMP, and QOI images. Each candidate needs two estimates: the pixels, preview, and thumbnail it will keep must fit the cache, and its peak decoding memory must fit the image limit. The peak counts the decoder's output, one narrowed or rotated copy, and for JPEG the whole file, which the image crate reads first. The worker evicts cached images to make room for the retained size before decoding. Codec internals can use additional temporary memory, so this is not a process-wide RAM limit. File size and modification time validate cache hits. Changing the selection or folder keeps cached and in-flight preloads; refreshes, renames, and deletions invalidate them.

## Startup

`app/native.rs` starts the loader before creating the graphics device and preloads the file being opened, so a large image decodes while Vulkan initializes. The application adopts that decode when it selects the file. Previews, thumbnails, and zoom tiles are downscaled with SIMD box filtering in `services/resize.rs`; thumbnails come from the preview rather than the full image.

`video/gpu/shared_device.rs` creates the shared Vulkan device with only the queues flowa uses and imports it into libplacebo, because libplacebo creates every queue of every family, which costs over 100 ms on some NVIDIA drivers. If wgpu requests a feature structure the importer does not recognize, it falls back to libplacebo's own device creation. Hardware decoder detection creates CUDA and VA-API devices, so it runs on a background thread the first time Preferences needs the list.

During navigation, the canvas retains only the previous preview texture and its view transform. This frozen preview is separate from the selected image and cannot be copied or exported. The loading indicator waits 150 ms and fades in over 100 ms. The new image appears as soon as it is available, with no minimum indicator duration or image fade.

Decoded frames are shared through `Arc`. A frame holds 8-bit gray, gray with alpha, RGB, or RGBA, adding an alpha channel only when the image has one, so the decoder writes straight into the buffer the frame keeps; only 16-bit, float, and rotated images need a second buffer while decoding. Previews convert RGB and gray to egui colors directly, and tiles become RGBA only after cropping. They are not copied just to send them between workers. The tile worker in `services/tiles.rs` crops and downsamples visible regions, and a separate thumbnail worker in `services/thumbnails.rs` loads visible filmstrip entries.

`services/worker.rs` holds what background threads share. `spawn` names every thread `flowa-…`. `Worker` handles requests in order on one thread with bounded queues, wakes the UI with each result, and refuses requests instead of blocking when full. Owners keep a `Generation` they advance when they replace their image or folder; `Worker::spawn_tagged` skips requests from other generations before and after the work. The tile, thumbnail, and file action workers use `Worker`. The image loader keeps its own loop for its priority queue, and folder scans run one thread each so a slow folder never delays a newer one, but both use the same `Generation` and thread naming. A request to a stopped worker is logged; a result nobody receives is dropped.

GPU resources are created and evicted on the UI thread. The image renderer retains one preview texture and a bounded set of detailed tile textures. The filmstrip owns its separate bounded thumbnail cache. Each component uploads at most four completed results per UI pass. Native file dialogs, exports, trash, renames, and clipboard transfers run on a separate action worker. That worker retains clipboard ownership across requests for X11.

## Video ownership

`video/session.rs` holds `VideoSession`, the application's handle on playback.
`video/ffmpeg/` wraps FFmpeg objects without knowing about any decoder backend:
codec contexts, frames, packets, stream snapshots, hardware device references, and
format contexts. `ffmpeg/logging.rs` routes FFmpeg's log through the `log` crate and
captures the reason FFmpeg gives when a hardware decoder rejects a video, which the
inspector shows after software decoding takes over. `video/ffi/` holds bindings for FFmpeg, libplacebo, and SDL3 audio,
generated from `native/video/ffmpeg.h` and `native/video/bindings.h`, so struct
layouts come from the C headers rather than hand-written mirrors. Its `vulkan.rs`
gives both sets of bindings ash's Vulkan types.

`build.rs` sets the `video_playback` cfg when the `video` feature targets Linux or
Windows. Without it, `video/unsupported.rs` supplies an uninhabited player, so
`VideoSession` has one implementation that reports playback as unavailable.

`video/demux/` opens the file, selects the streams, and reads and seeks packets.
`video/audio/` decodes and resamples audio into a feed that SDL3 pulls from at the playback rate, stretching it with Signalsmith Stretch or letting SDL resample it, and owns SDL3 output. `video/subtitles/` decodes subtitle packets and files beside the video into timed cues; `ui/subtitles.rs` draws the cues each snapshot carries over the picture. A video with an
audio track still plays, silently and timed by the wall clock, when no audio output
device can be opened. Input owners retain stable interruption callbacks through
close. Codec contexts keep their setup, including any callback storage, until
codec-worker shutdown.

`video/decoding/mod.rs` defines the `Decoder` trait: packets in, frames out, without
blocking playback. `software/` runs FFmpeg's CPU decoders on a worker thread and
transfers frames through a checked type that rejects hardware pixel formats.
`hardware/` holds `HardwareDecoder`, shared by every hardware API, and one file per
API (`nvdec.rs`, `vulkan.rs`, `vaapi.rs`) that creates its FFmpeg device on the
rendering GPU. `VideoDecoder` in `settings/model.rs` is the one list of decoders, and
`backend.rs` is the only place that maps a setting to its implementation. `selection.rs` opens the first backend that works, replays the first
packets into the next one when it fails, and reads packets through a `PacketSource`
so it does not depend on playback. `capabilities.rs` probes which backends open,
for Preferences.

Hardware frames keep the Vulkan device owner in `video/gpu/mod.rs` alive. That owner
holds the device, which never changes after creation, and exposes the primitives
the hardware APIs need. `video/presentation/` draws frames: `Presenter` owns a
libplacebo renderer and the wgpu texture ring, and keeps the device alive until both
are destroyed. `renderer.rs` keeps in-flight frame references until their timeline
value completes. `frame_import.rs` is the one place that decides which hardware
storage needs a copy, and `frame_transfer.rs` copies NVDEC frames and Vulkan decode
images into sampleable planes without CPU readback, retiring copy command buffers
after GPU completion.
`native/video/placebo.c` is the only C: frame import, which libplacebo implements
in a header, and the libplacebo macros and exported data Rust cannot link.

`video/playback/` schedules frames, runs the demux and audio worker, and decodes earlier frames in the background while the user steps backward.
`pipeline.rs` couples the engine with the presenter and has the presenter release
its frames before the engine drops the decoder that made them. `service.rs` is the
UI-facing `Player`. When the device has a second graphics queue, it hands requests
through `mailbox.rs` to the pipeline on the thread in `playback_thread.rs`. The
presenter still requires Vulkan even for CPU decoding.

The shared Vulkan path is enabled in source for Linux and Windows; only Linux
has native runtime validation. Metal presentation and additional renderer paths
remain in the [backend roadmap](native/video/BACKENDS.md).

## Coordinate system

The image is centered in the canvas. Horizontal/vertical flips apply in source coordinates, followed by clockwise quarter-turn rotation, zoom, and pan. Source-to-screen and screen-to-source transforms are inverses. Pointer-centered zoom adjusts pan so the image point underneath the pointer stays fixed. The actual-pixels action accounts for native display scale.

## Color adjustments

`viewer/adjustments.rs` holds brightness, contrast, saturation, and gamma, using libplacebo's definitions: contrast scales every channel from black, saturation scales color away from BT.709 luma, brightness is added afterward, and gamma raises the result to `1 / gamma`, all on gamma-encoded values. The canvas keeps them for the session; they never change copies or exports. Videos pass them to libplacebo. Images go through `ui/rendering/adjusted.rs`, an egui paint callback with its own wgpu pipeline in `adjust.wgsl` that repeats those steps and then writes colors the way egui's shader does, so blending and dithering match. Each pass stages the quads' corners and adjustments into one uniform buffer read with dynamic offsets. Neutral adjustments use egui's ordinary textured meshes.

The shader must sample a texture in the same frame it is uploaded, which egui's own textures cannot guarantee from a callback. `ui/rendering/image_texture.rs` therefore creates preview and tile textures on the window's device, registers them with egui for the mesh path, and keeps a bind group for the shader. Without an attached renderer, as in UI tests, it falls back to egui textures drawn without adjustments.

Each tile has a source rectangle and a texture. The renderer calculates visible source bounds, picks a power-of-two resolution level, and paints transformed quads. A one-sample overlap provides neighboring pixels for bilinear filtering. Painting a tile first restores the canvas/checkerboard in its core region so semitransparent pixels do not blend twice over the underlying preview. Until a tile arrives, a resident tile up to three levels coarser, or the resident tiles one level finer, stands in over its region, so a zoom step never drops back to the preview.

## Decoding

`services/image_decode/` exposes `decode`, `thumbnail`, and `preload_estimate`. An `ImageFile` picks the decoder by format: `RasterFile` in `raster.rs` or `VectorFile` in `vector.rs`, each wrapping one path and its memory `Budget`. `color.rs` converts embedded ICC profiles to sRGB, and `export.rs` writes transformed copies. Services depend on viewer types such as `DecodedImage` and `View`, never the reverse.

Pixel sizes are `[u32; 2]` outside the UI, which uses egui's `Vec2`. `utils/size.rs` fits sizes into boxes, either shrinking only or scaling both ways, and `services/resize.rs` resamples pixels.

`VectorFile` parses SVGs into a `viewer/vector.rs` `VectorImage`, which renders any region at any scale. A decoded SVG keeps it beside pixels at the intrinsic size, which copying and exporting use. Its preview and thumbnail are rendered to fill their full size, and fitting always enlarges it. A `TileSource` is raster pixels, which stop adding detail at one sample per pixel; a `VectorImage`, which renders tiles at finer levels past 100% zoom so SVGs stay sharp at any magnification; or a `RegionSource`, for images too large to hold whole.

`banded/` opens images whose decoded pixels would exceed the image memory limit, band by band. A band is a run of rows that decodes without the rows above it, and each format supplies a `BandSource` that decodes any run of rows. `banded/jpeg.rs` handles sequential three-component JPEGs with restart markers at MCU-row boundaries: `restart_index.rs` finds the markers in one pass, and a band decode gives zune-jpeg the original headers, with the frame height rewritten, plus only that band's data. Vertically subsampled JPEGs decode one extra band on each side, so chroma is interpolated from real neighbors and bands match a whole-image decode exactly. `jpeg_header.rs` reads JPEG headers without the image data, because the image crate loads a whole JPEG into memory before reporting its size. `banded/tiff.rs` reads 8- and 16-bit gray or RGB TIFFs, with or without alpha, whose strips or rows of tiles are compressed separately, keeping a pool of parsed decoders. A PNG is one compressed stream, so `banded/png/` reads its IDAT chunks, inflates them with miniz_oxide, and undoes the row filters itself. It decodes the image once on its own thread while workers convert each band and shrink it into the reduced copy. At the start of every band it keeps a checkpoint: a copy of the decompressor's state, the last 32 KiB of output that back-references may reach, and the previous unfiltered row. A tile resumes from the checkpoint of its band, so PNGs need no disk and about 180 KB of memory per band of roughly 16 MiB. Interlaced PNGs, progressive JPEGs, and planar or rotated TIFFs still report the limit. Pixels stay RGB unless the image has alpha. Opening a random-access source decodes every band in parallel into a copy reduced by a power of two to fit half the limit, which the preview and coarse tiles come from. Finer tiles decode the full-width band of rows they span, split into pieces that start on band boundaries, and the most recent bands are cached within the other half of the limit, keeping at least four so the tile rows on screen never evict each other. `DecodedImage::regions` holds this `BandedImage` as a viewer `RegionSource`, and its frame holds only the preview, so copying and exporting are refused. Filmstrip thumbnails decode one row from each of evenly spaced bands, or decode a PNG once.

## Dragging files out

Winit accepts dropped files but cannot start a drag, so `services/drag_out/` adds a drag source per Linux display protocol, built from the window handles at startup. On Wayland it attaches a second event queue to the window's connection with its own seat, pointer, and data device; pointer events reach every pointer object of a client, so it knows the press serial that `start_drag` must name, and a thread answers the compositor's data requests. On X11 the UI thread releases winit's automatic pointer grab through Xlib, and a thread with its own connection grabs the pointer, speaks XDND to aware windows under it, and serves the file list as `XdndSelection`. Either way the files go as a `text/uri-list`. The window never sees the button release that ends the drag, so the next frame's raw input gets one added. Without a drag source, as on other platforms, filmstrip items keep dragging to scroll.

## Persistence and file operations

Settings use a version-tolerant serde model with field defaults and validated ranges. The ranges are constants in `settings/model.rs` shared with the preference controls. Saves write a temporary sibling before replacing the preferences file. The app persists changed settings on a two-second interval and on exit.

The recent list holds files and folders opened explicitly, through dialogs, drag and drop, the command line, or the welcome screen. Browsing within a folder does not change it. The file on screen at exit is saved separately so "Reopen the last image" returns to it.

Rotation and flips never modify the original file. Exports encode a temporary sibling and replace the chosen destination after success. The source path cannot be selected as the export destination. Renames reject path traversal, Windows reserved names, and existing destinations. Deletion always requires an in-app confirmation and uses the system trash.

## Scope

The large-image renderer reduces GPU memory pressure and upload latency. Decoding still needs CPU memory for the complete image, except for the JPEG, TIFF, and PNG layouts `banded/` reads. Another format joins by implementing `BandSource`; streams that only decode forward can keep checkpoints as PNG does. Full HDR or monitor-specific color management would require a higher-precision texture path and explicit display transforms.
