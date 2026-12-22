cbuffer IrParams : register(b0) {
    uint pixel_format; // 0=R8, 1=R16, 2=NV12, 3=YUY2, 4=BGRA8
    uint color_mode;   // 0=Original, 1=Enhanced, 2=NightVision, 3=Ironbow, 4=Inferno, 5=Invert
    uint flags;        // bit0=mirror_h, bit1=flip_v, bit2=is_color_camera
    float tex_width;

    float tex_height;
    float range_min;
    float range_max;
    float brightness;

    float contrast;
    float gamma;
    float sharpen;
    float _pad0;
};

Texture2D tex0 : register(t0);
Texture2D tex1 : register(t1);
SamplerState linear_sampler : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut vs_main(uint vid : SV_VertexID) {
    VSOut o;
    float2 uv = float2((vid << 1) & 2, vid & 2);
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}

float3 yuv_to_rgb(float y, float u, float v) {
    float r = y + 1.402 * v;
    float g = y - 0.344136 * u - 0.714136 * v;
    float b = y + 1.772 * u;
    return saturate(float3(r, g, b));
}

float3 sample_raw(float2 uv, bool keep_color) {
    if (pixel_format == 0 || pixel_format == 1) {
        float v = tex0.Sample(linear_sampler, uv).r;
        return float3(v, v, v);
    } else if (pixel_format == 2) {
        float y = tex0.Sample(linear_sampler, uv).r;
        if (!keep_color) {
            return float3(y, y, y);
        }
        float2 c = tex1.Sample(linear_sampler, uv).rg - float2(0.5, 0.5);
        return yuv_to_rgb(y, c.x, c.y);
    } else if (pixel_format == 3) {
        float px = clamp(uv.x * tex_width, 0.0, max(tex_width - 1.0, 0.0));
        uint ix = (uint)px;
        uint pair_x = ix >> 1;
        uint iy = (uint)clamp(uv.y * tex_height, 0.0, max(tex_height - 1.0, 0.0));
        float4 packed = tex0.Load(int3(pair_x, iy, 0));
        float y = ((ix & 1) == 0) ? packed.r : packed.b;
        if (!keep_color) {
            return float3(y, y, y);
        }
        return yuv_to_rgb(y, packed.g - 0.5, packed.a - 0.5);
    } else {
        float3 rgb = tex0.Sample(linear_sampler, uv).rgb;
        if (!keep_color) {
            float l = dot(rgb, float3(0.299, 0.587, 0.114));
            return float3(l, l, l);
        }
        return rgb;
    }
}

float3 colormap_ironbow(float t) {
    float3 c0 = float3(0.02, 0.02, 0.08);
    float3 c1 = float3(0.18, 0.04, 0.48);
    float3 c2 = float3(0.75, 0.10, 0.42);
    float3 c3 = float3(0.96, 0.48, 0.08);
    float3 c4 = float3(0.99, 0.90, 0.35);
    float3 c5 = float3(1.00, 1.00, 0.96);

    float s = saturate(t) * 5.0;
    if (s < 1.0) return lerp(c0, c1, s);
    if (s < 2.0) return lerp(c1, c2, s - 1.0);
    if (s < 3.0) return lerp(c2, c3, s - 2.0);
    if (s < 4.0) return lerp(c3, c4, s - 3.0);
    return lerp(c4, c5, s - 4.0);
}

float3 colormap_inferno(float t) {
    float3 c0 = float3(0.00, 0.00, 0.02);
    float3 c1 = float3(0.26, 0.04, 0.41);
    float3 c2 = float3(0.58, 0.15, 0.40);
    float3 c3 = float3(0.87, 0.32, 0.23);
    float3 c4 = float3(0.99, 0.65, 0.04);
    float3 c5 = float3(0.99, 0.99, 0.64);

    float s = saturate(t) * 5.0;
    if (s < 1.0) return lerp(c0, c1, s);
    if (s < 2.0) return lerp(c1, c2, s - 1.0);
    if (s < 3.0) return lerp(c2, c3, s - 2.0);
    if (s < 4.0) return lerp(c3, c4, s - 3.0);
    return lerp(c4, c5, s - 4.0);
}

float3 colormap_nightvision(float t) {
    float v = saturate(t);
    float r = v * 0.12 + pow(v, 3.0) * 0.35;
    float g = saturate(pow(v, 0.88) * 1.08);
    float b = v * 0.16 + pow(v, 3.0) * 0.28;
    return float3(r, g, b);
}

float4 ps_main(VSOut input) : SV_Target {
    float2 uv = input.uv;
    if ((flags & 1) != 0) uv.x = 1.0 - uv.x;
    if ((flags & 2) != 0) uv.y = 1.0 - uv.y;

    bool is_color_cam = (flags & 4) != 0;
    bool keep_color = is_color_cam && (color_mode == 0 || color_mode == 1);

    float3 col = sample_raw(uv, keep_color);

    // Optional GPU unsharp mask
    float eff_sharpen = sharpen + ((color_mode == 1) ? 0.55 : 0.0);
    if (eff_sharpen > 0.001 && tex_width > 1.0 && tex_height > 1.0) {
        float2 step_uv = float2(1.0 / tex_width, 1.0 / tex_height);
        float3 n0 = sample_raw(uv + float2( step_uv.x, 0.0), keep_color);
        float3 n1 = sample_raw(uv + float2(-step_uv.x, 0.0), keep_color);
        float3 n2 = sample_raw(uv + float2(0.0,  step_uv.y), keep_color);
        float3 n3 = sample_raw(uv + float2(0.0, -step_uv.y), keep_color);
        float3 blur = 0.25 * (n0 + n1 + n2 + n3);
        col = col + (col - blur) * eff_sharpen;
    }

    // Dynamic range normalization (crucial for 10/12-bit-in-16-bit Windows Hello IR sensors!)
    float denom = max(range_max - range_min, 0.0005);
    col = saturate((col - range_min) / denom);

    // Brightness, contrast, gamma
    col = saturate((col - 0.5) * contrast + 0.5 + brightness);
    float inv_gamma = 1.0 / max(gamma, 0.1);
    col = pow(max(col, 0.0), inv_gamma);

    if (color_mode == 1) {
        // S-curve local contrast boost
        col = saturate(col * col * (3.0 - 2.0 * col) * 0.55 + col * 0.45);
    } else if (color_mode == 2) {
        float l = dot(col, float3(0.299, 0.587, 0.114));
        col = colormap_nightvision(l);
    } else if (color_mode == 3) {
        float l = dot(col, float3(0.299, 0.587, 0.114));
        col = colormap_ironbow(l);
    } else if (color_mode == 4) {
        float l = dot(col, float3(0.299, 0.587, 0.114));
        col = colormap_inferno(l);
    } else if (color_mode == 5) {
        col = 1.0 - col;
    }

    return float4(saturate(col), 1.0);
}
