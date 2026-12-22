cbuffer EguiGlobals : register(b0) {
    float2 screen_size_points;
    float2 _pad;
};

struct VSIn {
    float2 pos   : POSITION;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

struct VSOut {
    float4 pos   : SV_Position;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

VSOut vs_main(VSIn v) {
    VSOut o;
    o.pos = float4(
        2.0 * v.pos.x / screen_size_points.x - 1.0,
        1.0 - 2.0 * v.pos.y / screen_size_points.y,
        0.0,
        1.0
    );
    o.uv = v.uv;
    o.color = v.color;
    return o;
}

Texture2D font_tex : register(t0);
SamplerState font_sampler : register(s0);

float4 ps_main(VSOut i) : SV_Target {
    float4 tex = font_tex.Sample(font_sampler, i.uv);
    return i.color * tex;
}
