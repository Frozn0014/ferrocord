// The overlay's shaders on Linux, compiled when the first frame is drawn.
//
// `app_*` draws the app's own frame again, changed: the member list moved
// down (`shift` on Windows), the text of deleted messages and of those with
// your keywords recoloured (`tint`), and the theme (`recolor`). `ui_*` draws
// egui's triangles over that.
//
// Colours are worked on as sRGB, which is what the frame holds. A target
// whose format converts (`…_SRGB`) reads and writes linear values, so those
// are converted here.

fn to_srgb(c: vec3<f32>) -> vec3<f32> {
    let low = c * 12.92;
    let high = 1.055 * pow(max(c, vec3(0.0)), vec3(1.0 / 2.4)) - 0.055;
    return select(high, low, c <= vec3(0.0031308));
}

fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow(max((c + 0.055) / 1.055, vec3(0.0)), vec3(2.4));
    return select(high, low, c <= vec3(0.04045));
}

@vertex
fn app_vs(@builtin(vertex_index) id: u32) -> @builtin(position) vec4<f32> {
    // One triangle covering the whole target.
    let p = vec2<f32>(f32((id << 1u) & 2u), f32(id & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

struct Theme {
    // The line count (u32 bits) and reach².
    head: vec4<f32>,
    lines: array<vec4<f32>, LINES>,
}

struct App {
    // left, top, right, bottom
    area: vec4<i32>,
    // How far down it moves, the background's inset, the number of rects,
    // and flags: 1 premultiplied, 2 the format converts, 4 a theme is on.
    by: i32,
    inset: i32,
    count: i32,
    flags: i32,
    holes: array<vec4<i32>, HOLES>,
    rects: array<vec4<i32>, RECTS>,
    colors: array<vec4<f32>, RECTS>,
}

@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var<uniform> theme: Theme;
@group(0) @binding(2) var<uniform> app: App;

fn inside(p: vec2<i32>, r: vec4<i32>) -> bool {
    return p.x >= r.x && p.y >= r.y && p.x < r.z && p.y < r.w;
}

// A pixel of the frame: its colour as unpremultiplied sRGB, and its alpha.
fn pixel(p: vec2<i32>) -> vec4<f32> {
    let last = vec2<i32>(textureDimensions(frame)) - 1;
    let c = textureLoad(frame, clamp(p, vec2(0), last), 0);
    var rgb = c.rgb;
    if (app.flags & 1) != 0 {
        rgb = select(vec3(0.0), rgb / max(c.a, 1e-6), c.a > 0.0);
    }
    if (app.flags & 2) != 0 {
        rgb = to_srgb(rgb);
    }
    return vec4(saturate(rgb), c.a);
}

// See `tint` for what this does and why.
fn tint(p: vec2<i32>, rgb: vec3<f32>, to: vec3<f32>) -> vec3<f32> {
    var cover = saturate((rgb - BACKGROUND) / (TEXT - BACKGROUND));
    let around = (pixel(p - vec2(1, 0)).rgb + rgb + pixel(p + vec2(1, 0)).rgb) / 3.0;
    let chroma = max(around.r, max(around.g, around.b)) - min(around.r, min(around.g, around.b));
    cover *= saturate(1.0 - (chroma - 0.25) * 4.0);
    return saturate(rgb + (to - TEXT) * cover);
}

// `theme::Field::map`, step for step, like `recolor`'s shader.
fn recolor(c: vec3<f32>) -> vec3<f32> {
    let reach2 = theme.head.y;
    var total = vec3(0.0);
    var weights = 0.0;
    var nearest2 = 1e30;
    let count = bitcast<u32>(theme.head.x);
    for (var i = 0u; i < count; i++) {
        let at = i * LINE_SIZE;
        let start = theme.lines[at];
        let along = theme.lines[at + 1u].xyz;
        let t = saturate(dot(c - start.xyz, along) * start.w);
        let off_line = c - (start.xyz + along * t);
        let off_box = c - clamp(c, start.xyz + min(along, vec3(0.0)), start.xyz + max(along, vec3(0.0)));
        let d2 = max(dot(off_box, off_box), TUBE * TUBE * dot(off_line, off_line));
        nearest2 = min(nearest2, d2);
        if d2 < reach2 {
            let w = 1.0 / ((d2 + EPSILON) * (d2 + EPSILON));
            let own = saturate((c - start.xyz) * theme.lines[at + 4u].xyz);
            let blend = t + (own - t) * theme.lines[at + 5u].xyz;
            total += (theme.lines[at + 2u].xyz + theme.lines[at + 3u].xyz * blend) * w;
            weights += w;
        }
    }
    if nearest2 >= reach2 || weights == 0.0 {
        return c;
    }
    var fade = 1.0 - nearest2 / reach2;
    fade *= fade;
    return saturate(c + total * (fade / weights));
}

// A pixel of the member list's plain background: near the first of its
// corners that nothing covers.
fn background() -> vec2<i32> {
    let near = app.area.xy + vec2(app.inset);
    let far = app.area.zw - vec2(app.inset + 1);
    var corners = array(near, vec2(far.x, near.y), vec2(near.x, far.y), far);
    for (var c = 0; c < 4; c++) {
        var covered = false;
        for (var i = 0; i < HOLES; i++) {
            covered = covered || inside(corners[c], app.holes[i]);
        }
        if !covered {
            return corners[c];
        }
    }
    return near;
}

@fragment
fn app_fs(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let p = vec2<i32>(position.xy);
    // Where the app drew what's shown here: see `shift`.
    var source = p;
    if inside(p, app.area) {
        source = vec2(p.x, p.y - app.by);
        var in_hole = false;
        var from_menu = false;
        for (var i = 0; i < HOLES; i++) {
            in_hole = in_hole || inside(p, app.holes[i]);
            from_menu = from_menu || inside(source, app.holes[i]);
        }
        if in_hole {
            source = p;
        } else if p.y < app.area.y + app.by || from_menu {
            source = background();
        }
    }
    let c = pixel(source);
    var rgb = c.rgb;
    var tinted = false;
    for (var i = 0; i < app.count; i++) {
        if inside(source, app.rects[i]) {
            rgb = tint(source, rgb, app.colors[i].rgb);
            // Text that turned colour keeps it whatever the theme.
            tinted = any(rgb != c.rgb);
            break;
        }
    }
    if (app.flags & 4) != 0 && !tinted {
        rgb = recolor(rgb);
    }
    if (app.flags & 2) != 0 {
        rgb = to_linear(rgb);
    }
    if (app.flags & 1) != 0 {
        rgb *= c.a;
    }
    return vec4(rgb, c.a);
}

struct Screen {
    // In points.
    size: vec2<f32>,
    // 1 if the target's format converts.
    linear: u32,
}

var<immediate> screen: Screen;
@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var samples: sampler;

struct Varying {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
}

@vertex
fn ui_vs(@location(0) position: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>) -> Varying {
    var out: Varying;
    out.position = vec4(2.0 * position / screen.size - 1.0, 0.0, 1.0);
    out.uv = uv;
    out.color = color;
    return out;
}

@fragment
fn ui_fs(in: Varying) -> @location(0) vec4<f32> {
    let c = in.color * textureSample(image, samples, in.uv);
    if screen.linear == 0u || c.a <= 0.0 {
        return c;
    }
    return vec4(to_linear(saturate(c.rgb / c.a)) * c.a, c.a);
}
