// herdrapp cell renderer: cell backgrounds from a cols x rows texture, then
// instanced quads for glyphs, decorations, the cursor and image previews.
// Colors are sRGB bytes blended as-is, like cairo in a VTE window.

struct Globals {
    screen: vec2<f32>,
    cell: vec2<f32>,
    grid: vec2<f32>,
    origin: vec2<f32>,
    default_bg: vec4<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var backgrounds: texture_2d<f32>;

@group(1) @binding(0) var image: texture_2d<f32>;
@group(1) @binding(1) var nearest_sampler: sampler;
@group(1) @binding(2) var linear_sampler: sampler;

struct BgOut {
    @builtin(position) position: vec4<f32>,
};

@vertex
fn vs_background(@builtin(vertex_index) index: u32) -> BgOut {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: BgOut;
    out.position = vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0);
    return out;
}

@fragment
fn fs_background(in: BgOut) -> @location(0) vec4<f32> {
    // Column c spans [floor(c * pitch), floor((c + 1) * pitch)), as on the CPU.
    let pixel = floor(in.position.xy - globals.origin);
    let cell = ceil((pixel + 1.0) / globals.cell) - 1.0;
    if (cell.x >= 0.0 && cell.y >= 0.0 && cell.x < globals.grid.x && cell.y < globals.grid.y) {
        return textureLoad(backgrounds, vec2<i32>(cell), 0);
    }
    return globals.default_bg;
}

struct QuadIn {
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) uv: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) kind: u32,
};

struct QuadOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) kind: u32,
};

@vertex
fn vs_quad(@builtin(vertex_index) index: u32, quad: QuadIn) -> QuadOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    let corner = corners[index];
    let pixel = quad.pos + corner * quad.size;
    var out: QuadOut;
    out.position = vec4<f32>(
        pixel.x / globals.screen.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.screen.y * 2.0,
        0.0,
        1.0,
    );
    let dims = vec2<f32>(textureDimensions(image));
    out.uv = (quad.uv.xy + corner * quad.uv.zw) / dims;
    out.color = quad.color;
    out.kind = quad.kind;
    return out;
}

@fragment
fn fs_quad(in: QuadOut) -> @location(0) vec4<f32> {
    switch in.kind {
        // Glyph coverage tinted with the cell's foreground.
        case 0u: {
            let a = textureSampleLevel(image, nearest_sampler, in.uv, 0.0).a * in.color.a;
            return vec4<f32>(in.color.rgb * a, a);
        }
        // Color glyph, already premultiplied.
        case 1u: {
            return textureSampleLevel(image, nearest_sampler, in.uv, 0.0) * in.color.a;
        }
        // Solid rectangle.
        case 2u: {
            return vec4<f32>(in.color.rgb * in.color.a, in.color.a);
        }
        // Image preview, straight alpha, filtered.
        default: {
            let t = textureSampleLevel(image, linear_sampler, in.uv, 0.0);
            return vec4<f32>(t.rgb * t.a, t.a);
        }
    }
}

// Image layers: implicit derivatives pick the mip level, so pages and photos
// downscale cleanly at any zoom.
@fragment
fn fs_image(in: QuadOut) -> @location(0) vec4<f32> {
    let t = textureSample(image, linear_sampler, in.uv);
    return vec4<f32>(t.rgb * t.a, t.a);
}
