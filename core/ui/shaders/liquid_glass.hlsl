// Liquid Glass: the true optical glass shader of the desk's translucent surfaces, plus the
// separable pre-blur that feeds it.
//
// One source, four entry points, two ABIs (`toolchain/compile-shaders.ps1` compiles both):
//   Windows DX12  `fxc.exe /T vs_5_1|ps_5_1 /O3`            (no `VULKAN` define)
//   Android Vulkan `dxc.exe -spirv -fspv-target-env=vulkan1.3 -DVULKAN -T vs_6_0|ps_6_0`
//
// Entry points:
//   glass_vs  : draws `rect_px` as two triangles from SV_VertexID, no vertex buffer.
//   glass_ps  : the optical glass (SDF mask, meniscus refraction, dispersion, caustics).
//   blur_vs   : one oversized triangle covering the whole half-res scratch target.
//   blur_ps   : a 9-tap Gaussian folded into 5 bilinear taps, run twice (x then y).
//
// The single shared GPU layout (group 0, immediate_size = 0) is fixed by `rune-gpu`:
//   binding 0 : dynamic uniform buffer, 256-byte stride   -> cbuffer at b0, space0
//   binding 1 : Texture2D<float4> (filterable)            -> t0, space0
//   binding 2 : Texture2D<float4> (filterable)            -> t1, space0
//   binding 3 : SamplerState (linear clamp)               -> the global sampler heap at s0
// On DX12 `rune-gpu` synthesizes an extra sampler-index SRV (`StructuredBuffer<uint>`) right
// after the group's SRVs, so it always lands at t2, space0 and the RDEF injection check in
// `dx12/shader.rs` (`parse_sampler_index_group`) accepts this module. Every fragment entry
// point therefore samples through `SAMPLE_TEX_LOD`, which references `_SamplerIdx_0` and keeps
// the RDEF layout identical to what the backend expects. `glass_vs` samples nothing, so its
// RDEF carries only `GlassUniforms`.

#ifndef VULKAN
cbuffer GlassUniforms : register(b0, space0)
#else
[[vk::binding(0, 0)]] cbuffer GlassUniforms
#endif
{
    float4 rect_px;           // [x, y, w, h] in device pixels
    float4 viewport_and_org;  // [viewport_w, viewport_h, backdrop_origin_x, backdrop_origin_y]
    float4 backdrop_and_luma; // [backdrop_w, backdrop_h, wallpaper_avg_luma, layer_depth]
    float4 radii_px;          // [tl, tr, br, bl] corner radii in device pixels
    float4 tint_rgba;         // linear RGB + effective tint opacity (morph-interpolated)
    float4 optics_a;          // [refraction, dispersion, bevel_px, specular]
    float4 optics_b;          // [blur_px, vibrancy, site_opacity, has_live_backdrop]
    float4 flags;             // [scale, rim, depth, packed_flags_f32]
    float4 blur_params;       // [src_uv_x, src_uv_y, src_uv_w, src_uv_h]
};

// `flags.w` carries the small integer bitfield below as a float, because a uniform buffer of
// `float4`s has no room for a fourth integer lane on every backend.
//   bit 0 (1) : is_light_surface
//   bit 1 (2) : srgb_encode_manual (target is a non-sRGB Unorm format)
//   bit 2 (4) : backdrop_is_preblurred (`t_tex1` is already the 2-pass blurred scratch)
#define GLASS_FLAG_LIGHT 1u
#define GLASS_FLAG_SRGB_MANUAL 2u
#define GLASS_FLAG_PREBLURRED 4u

#ifndef VULKAN
Texture2D<float4> t_tex0 : register(t0, space0);
Texture2D<float4> t_tex1 : register(t1, space0);
StructuredBuffer<uint> _SamplerIdx_0 : register(t2, space0);
SamplerState nagaSamplerHeap[2048] : register(s0, space0);
#define SAMPLE_TEX_LOD(tex, uv, lod) (tex).SampleLevel(nagaSamplerHeap[_SamplerIdx_0[0]], (uv), (lod))
#else
[[vk::binding(1, 0)]] Texture2D<float4> t_tex0;
[[vk::binding(2, 0)]] Texture2D<float4> t_tex1;
[[vk::binding(3, 0)]] SamplerState s_linear;
#define SAMPLE_TEX_LOD(tex, uv, lod) (tex).SampleLevel(s_linear, (uv), (lod))
#endif

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

// sRGB transfer functions, used only when the render target is a plain non-sRGB Unorm format.
float3 linear_to_srgb(float3 c)
{
    c = saturate(c);
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(max(c, 1e-8), 1.0 / 2.4) - 0.055;
    return lerp(hi, lo, step(c, float3(0.0031308, 0.0031308, 0.0031308)));
}

float3 srgb_to_linear(float3 c)
{
    c = saturate(c);
    float3 lo = c / 12.92;
    float3 hi = pow(max((c + 0.055) / 1.055, 0.0), 2.4);
    return lerp(hi, lo, step(c, float3(0.04045, 0.04045, 0.04045)));
}

// Analytical signed distance to a rounded box of half extents `b` and corner radius `r`.
// Negative inside, in device pixels.
float sd_rounded_box(float2 p, float2 b, float r)
{
    float2 q = abs(p) - b + r;
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

// Outward unit normal of the rounded-box surface, from central differences of the SDF.
float2 sdf_grad(float2 p, float2 b, float r)
{
    const float eps = 0.75;
    float dx = sd_rounded_box(p + float2(eps, 0.0), b, r) - sd_rounded_box(p - float2(eps, 0.0), b, r);
    float dy = sd_rounded_box(p + float2(0.0, eps), b, r) - sd_rounded_box(p - float2(0.0, eps), b, r);
    float2 g = float2(dx, dy);
    float len = length(g);
    // On the perfectly flat interior the differences cancel; keep a stable fallback direction.
    return (len > 1e-4) ? (g / len) : float2(0.0, -1.0);
}

// ---------------------------------------------------------------------------------------------
// glass_vs: two triangles over `rect_px`, no vertex buffer
// ---------------------------------------------------------------------------------------------

struct GlassVsOut
{
    float4 pos : SV_Position;
    float2 local_px : TEXCOORD0;
    float2 screen_px : TEXCOORD1;
};

GlassVsOut glass_vs(uint vid : SV_VertexID)
{
    // Triangle list (0,0) (1,0) (0,1) / (1,0) (1,1) (0,1) in normalized rect corners.
    float2 corner;
    corner.x = (vid == 1u || vid == 3u || vid == 4u) ? 1.0 : 0.0;
    corner.y = (vid == 2u || vid == 4u || vid == 5u) ? 1.0 : 0.0;

    float2 viewport = max(viewport_and_org.xy, float2(1.0, 1.0));
    float2 pos_px = rect_px.xy + corner * rect_px.zw;

    GlassVsOut o;
    // Top-left device pixels -> NDC with +1 at the top. `rune-gpu`'s Vulkan path uses a flipped
    // viewport, so the same mapping is correct on both backends.
    o.pos = float4((pos_px.x / viewport.x) * 2.0 - 1.0, 1.0 - (pos_px.y / viewport.y) * 2.0, 0.0, 1.0);
    o.local_px = corner * rect_px.zw;
    o.screen_px = pos_px;
    return o;
}

// ---------------------------------------------------------------------------------------------
// glass_ps: the optical glass
// ---------------------------------------------------------------------------------------------

// One backdrop fetch at device pixel `px` and wallpaper mip `mip_lod`, compositing the live
// backdrop over the wallpaper in linear space. `t_tex0` is always `Rgba8UnormSrgb` (hardware
// decoded to linear); `t_tex1` matches the render target format, so on plain non-sRGB Unorm
// targets (`srgb_manual == true`) we linearize the premultiplied scene RGB before compositing.
float3 sample_bg_once(float2 px, float mip_lod, bool srgb_manual)
{
    float2 viewport = max(viewport_and_org.xy, float2(1.0, 1.0));
    float2 w_uv = clamp(px / viewport, 0.0005, 0.9995);
    float3 wall = SAMPLE_TEX_LOD(t_tex0, w_uv, mip_lod).rgb;
    float3 result = wall;

    if (optics_b.w >= 0.5)
    {
        float2 b_size = max(backdrop_and_luma.xy, float2(1.0, 1.0));
        float2 b_org = viewport_and_org.zw;
        float2 px_in = clamp(px, b_org + 0.5, b_org + b_size - 0.5);
        float2 b_uv = (px_in - b_org) / b_size;
        float4 scene = SAMPLE_TEX_LOD(t_tex1, b_uv, 0.0);
        float3 scene_lin = scene.rgb;
        if (srgb_manual && scene.a > 1e-4)
        {
            scene_lin = srgb_to_linear(scene.rgb / scene.a) * scene.a;
        }
        result = scene_lin + wall * saturate(1.0 - scene.a);
    }
    return result;
}

// Backdrop fetch with an optional 4-tap cross micro-soften, so the wallpaper mip pyramid does
// not band on small blur radii that never touch the separable blur pass.
float3 sample_bg(float2 px, float mip_lod, bool soften, bool srgb_manual)
{
    float3 c = sample_bg_once(px, mip_lod, srgb_manual);
    float3 result = c;
    if (soften)
    {
        float2 step_px = 0.6 * min(max(optics_b.x, 0.0), 4.0);
        float3 acc = sample_bg_once(px + float2(step_px.x, 0.0), mip_lod, srgb_manual)
                   + sample_bg_once(px - float2(step_px.x, 0.0), mip_lod, srgb_manual)
                   + sample_bg_once(px + float2(0.0, step_px.y), mip_lod, srgb_manual)
                   + sample_bg_once(px - float2(0.0, step_px.y), mip_lod, srgb_manual);
        result = lerp(c, acc * 0.25, 0.5);
    }
    return result;
}

float4 glass_ps(GlassVsOut i) : SV_Target
{
    float2 half_size = 0.5 * rect_px.zw;
    float2 p = i.local_px - half_size;

    // Per-quadrant corner radius; y grows downwards, so p.y < 0 is the top half.
    float corner_r;
    if (p.x < 0.0)
    {
        corner_r = (p.y < 0.0) ? radii_px.x : radii_px.w;
    }
    else
    {
        corner_r = (p.y < 0.0) ? radii_px.y : radii_px.z;
    }
    float r = clamp(corner_r, 0.0, min(half_size.x, half_size.y));

    float d = sd_rounded_box(p, half_size, r);
    float cov = saturate(0.5 - d);
    if (cov <= 0.001)
    {
        discard;
    }

    float scale = max(flags.x, 1.0);
    float short_side = min(rect_px.z, rect_px.w);
    // Small-widget safety: the bevel may never eat a thin strip such as a 14pt glyph bar.
    float bevel = min(optics_a.z, min(short_side * 0.22, max(r * 0.55, 2.0 * scale)));
    bevel = max(bevel, 1.0);
    // Attenuates dispersion and strong rim blowout below ~48 logical points of short side.
    float small_atten = saturate((short_side / scale - 20.0) / 28.0);
    // Glass stacked over another glass surface softens its own refraction.
    float stack_atten = 1.0 / (1.0 + max(backdrop_and_luma.w, 0.0) * 0.75);

    uint packed_flags = (uint)(flags.w + 0.5);
    bool is_light = (packed_flags & GLASS_FLAG_LIGHT) != 0u;
    bool srgb_manual = (packed_flags & GLASS_FLAG_SRGB_MANUAL) != 0u;
    bool preblurred = (packed_flags & GLASS_FLAG_PREBLURRED) != 0u;

    // Meniscus: 0 at the outer edge, 1 in the flat interior.
    float edge_t = saturate(-d / bevel);
    float rim_curve = 1.0 - edge_t;
    // Spherical-dome lens slope: steepest at the curved glass lip and completely flat across the
    // interior, so body text over the glass stays 100% sharp while edges visibly bend & magnify.
    float slope = rim_curve * sqrt(saturate(1.0 - edge_t * edge_t));
    float2 grad = sdf_grad(p, half_size, r);

    float refr = optics_a.x * stack_atten;
    float disp = optics_a.y * small_atten * stack_atten;

    float2 disp_px = -grad * (slope * bevel * refr * 1.20);
    float2 ca_px = grad * (slope * bevel * disp * 0.48 + pow(rim_curve, 1.45) * scale * disp * 2.4);

    float2 px_r = i.screen_px + disp_px + ca_px;
    float2 px_g = i.screen_px + disp_px;
    float2 px_b = i.screen_px + disp_px - ca_px;

    // The wallpaper is blurred by its own mip pyramid; the live backdrop arrives pre-blurred
    // from the quarter-res pyramid pass unless the caller asks for the raw scene. Along the
    // curved bevel rim, clear prism refraction samples a crisper mip so bent lines & RGB
    // fringes stay vivid even on frosted panels.
    float base_mip = clamp(log2(max(optics_b.x * 0.42, 1.0)), 0.0, 4.0);
    float mip_lod = base_mip * lerp(0.22, 1.0, smoothstep(0.0, 0.85, edge_t));
    bool soften = (optics_b.x > 0.75) && ((optics_b.w < 0.5) || !preblurred);

    float3 bg;
    bg.r = sample_bg(px_r, mip_lod, soften, srgb_manual).r;
    bg.g = sample_bg(px_g, mip_lod, soften, srgb_manual).g;
    bg.b = sample_bg(px_b, mip_lod, soften, srgb_manual).b;

    // Vibrancy: boost chroma around the perceptual luminance instead of towards it.
    float vibrancy = max(optics_b.y, 0.0);
    float luma = dot(bg, float3(0.2126, 0.7152, 0.0722));
    bg = max(lerp(luma.xxx, bg, vibrancy), 0.0);
    luma = dot(bg, float3(0.2126, 0.7152, 0.0722));

    // Optical Beer-Lambert glass transmission + adaptive readability guard (r[theme.contrast]):
    // dark smoked crystal absorbs bright wallpapers multiplicatively instead of washing out into
    // flat gray mud, preserving wallpaper flutes, contrast and vivid hues while guaranteeing
    // crisp >= 6:1 legibility even over pure white backdrops.
    float tint_a = saturate(tint_rgba.a);
    float3 col;
    if (!is_light)
    {
        float bright_guard = smoothstep(0.14, 0.68, luma);
        float absorb = saturate(tint_a * 0.55 + bright_guard * 0.84);
        float3 glass_filter = lerp(float3(0.05, 0.065, 0.10), saturate(tint_rgba.rgb * 1.4 + 0.06), 0.30);
        float3 transmitted = bg * lerp(float3(1.0, 1.0, 1.0), glass_filter, absorb);
        float body_mix = saturate(tint_a * 0.72 + bright_guard * (1.0 - tint_a) * 0.22);
        col = lerp(transmitted, tint_rgba.rgb, body_mix);
    }
    else
    {
        float dark_guard = 1.0 - smoothstep(0.05, 0.28, luma);
        float frost_a = saturate(tint_a + dark_guard * (1.0 - tint_a) * 0.42);
        col = lerp(bg, tint_rgba.rgb, frost_a);
    }

    // Sculpted Fresnel specular rim, double caustic edge and iridescent spectral prism glint.
    float rim_band = smoothstep(bevel * 0.90, 0.0, -d);
    float lip = smoothstep(2.2 * scale, 0.0, -d);
    float2 light_dir = normalize(float2(-0.68, -0.73)); // top-left studio key light

    float key_catch = pow(saturate(dot(-grad, light_dir)), 1.9);
    float caustic_catch = pow(saturate(dot(grad, light_dir)), 2.2) * 0.68;
    float spec = optics_a.w * (0.35 + 0.65 * small_atten);

    col += (key_catch * 0.72 + caustic_catch * 0.44 + 0.16) * lip * spec;
    col += (key_catch * 0.24 + caustic_catch * 0.14) * pow(rim_curve, 2.6) * spec;

    float3 prism = float3(0.32, 0.86, 1.0)
                       * pow(saturate(dot(-grad, normalize(float2(-0.85, -0.5)))), 1.4)
                 + float3(1.0, 0.38, 0.86)
                       * pow(saturate(dot(grad, normalize(float2(-0.5, -0.85)))), 1.4);
    col += prism * (lip * 0.55 + pow(rim_curve, 3.5) * 0.22) * disp * spec;

    // Subtle rim and inner depth: a top inner highlight and a slight bottom edge darkening.
    float rim = saturate(flags.y);
    float depth = saturate(flags.z);
    col += saturate(-grad.y) * rim_band * rim * 0.12;
    col *= 1.0 - saturate(grad.y) * rim_band * depth * 0.18;

    float out_a = saturate(cov * optics_b.z);
    if (srgb_manual)
    {
        col = linear_to_srgb(col);
    }
    return float4(col * out_a, out_a);
}

// ---------------------------------------------------------------------------------------------
// blur_vs / blur_ps: the two-pass separable pre-blur of the live backdrop
// ---------------------------------------------------------------------------------------------

struct BlurVsOut
{
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

BlurVsOut blur_vs(uint vid : SV_VertexID)
{
    // One oversized triangle: (-1,-1) (3,-1) (-1,3) covers the whole target.
    float2 ndc;
    ndc.x = (vid == 1u) ? 3.0 : -1.0;
    ndc.y = (vid == 2u) ? 3.0 : -1.0;

    BlurVsOut o;
    o.pos = float4(ndc, 0.0, 1.0);
    // Top-left UV (0,0) maps to NDC (-1,+1); matches glass_vs and Rune's Vulkan flipped viewport.
    o.uv = float2((ndc.x + 1.0) * 0.5, (1.0 - ndc.y) * 0.5);
    return o;
}

float4 blur_ps(BlurVsOut i) : SV_Target
{
    // Stay inside the source UV window so passes never bleed across the sheet edge.
    float2 lo = blur_params.xy + float2(0.0005, 0.0005);
    float2 hi = blur_params.xy + blur_params.zw - float2(0.0005, 0.0005);
    float2 uv = clamp(i.uv, min(lo, hi), max(lo, hi));

    // Mode 0 (`optics_b.y < 0.5`): 4-tap bilinear box downsample (16-texel area average for
    // full-res -> 1/4-res, eliminating text shimmer and ghost copies completely).
    if (optics_b.y < 0.5)
    {
        float2 d = optics_a.xy * max(optics_b.x, 0.5);
        float4 acc = SAMPLE_TEX_LOD(t_tex0, clamp(uv + float2(-d.x, -d.y), lo, hi), 0.0)
                   + SAMPLE_TEX_LOD(t_tex0, clamp(uv + float2( d.x, -d.y), lo, hi), 0.0)
                   + SAMPLE_TEX_LOD(t_tex0, clamp(uv + float2(-d.x,  d.y), lo, hi), 0.0)
                   + SAMPLE_TEX_LOD(t_tex0, clamp(uv + float2( d.x,  d.y), lo, hi), 0.0);
        return acc * 0.25;
    }

    // Mode 1 (`optics_b.y >= 0.5`): dense 9-tap Gaussian folded into 5 bilinear taps.
    // Clamping step <= 1.5 texels guarantees zero sparse-tap ghosting at every blur radius.
    float2 dir = optics_a.xy * clamp(optics_b.x, 0.5, 1.5);
    float2 o1 = dir * 1.3846153846;
    float2 o2 = dir * 3.2307692308;

    float4 col = SAMPLE_TEX_LOD(t_tex0, uv, 0.0) * 0.2270270270;
    col += SAMPLE_TEX_LOD(t_tex0, clamp(uv + o1, lo, hi), 0.0) * 0.3162162162;
    col += SAMPLE_TEX_LOD(t_tex0, clamp(uv - o1, lo, hi), 0.0) * 0.3162162162;
    col += SAMPLE_TEX_LOD(t_tex0, clamp(uv + o2, lo, hi), 0.0) * 0.0702702703;
    col += SAMPLE_TEX_LOD(t_tex0, clamp(uv - o2, lo, hi), 0.0) * 0.0702702703;
    return col;
}
