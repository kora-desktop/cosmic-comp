#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

// 0 full effect, 1 settled.
uniform float progress;
// 1 settle, 2 sheen, 3 dissolve.
uniform float effect;
// 1 while closing: the sweep runs the other way.
uniform float closing;
// Texture size in pixels.
uniform vec2 size;
// The window (without its shadow) inside the texture, in texture coordinates.
uniform vec4 win;

float hash(vec2 p) {
    return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453);
}

float value_noise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    return mix(mix(hash(i), hash(i + vec2(1.0, 0.0)), f.x),
               mix(hash(i + vec2(0.0, 1.0)), hash(i + vec2(1.0, 1.0)), f.x), f.y);
}

vec4 sample_tex(vec2 uv) {
    vec4 c = texture2D(tex, clamp(uv, 0.0, 1.0));
#if defined(NO_ALPHA)
    c.a = 1.0;
#endif
    return c;
}

// A 13-tap disc blur, cheap enough for the few frames it runs.
vec4 settle(vec2 uv, float strength) {
    float r = strength * strength * 16.0;
    if (r < 0.25)
        return sample_tex(uv);
    vec2 px = r / size;
    vec4 sum = sample_tex(uv) * 0.12;
    sum += sample_tex(uv + px * vec2(-0.326, -0.406)) * 0.075;
    sum += sample_tex(uv + px * vec2(-0.840, -0.074)) * 0.075;
    sum += sample_tex(uv + px * vec2(-0.696, 0.457)) * 0.075;
    sum += sample_tex(uv + px * vec2(-0.203, 0.621)) * 0.075;
    sum += sample_tex(uv + px * vec2(0.962, -0.195)) * 0.075;
    sum += sample_tex(uv + px * vec2(0.473, -0.480)) * 0.075;
    sum += sample_tex(uv + px * vec2(0.519, 0.767)) * 0.075;
    sum += sample_tex(uv + px * vec2(0.185, -0.893)) * 0.075;
    sum += sample_tex(uv + px * vec2(0.507, 0.064)) * 0.065;
    sum += sample_tex(uv + px * vec2(0.896, 0.412)) * 0.065;
    sum += sample_tex(uv + px * vec2(-0.322, -0.933)) * 0.065;
    sum += sample_tex(uv + px * vec2(-0.792, -0.598)) * 0.065;
    return sum;
}

void main() {
    vec2 uv = v_coords;
    float strength = 1.0 - clamp(progress, 0.0, 1.0);
    vec2 in_win = (uv - win.xy) / max(win.zw, vec2(1e-4));
    vec4 color;

    if (effect < 1.5) {
        color = settle(uv, strength);
    } else if (effect < 2.5) {
        color = sample_tex(uv);
        // A soft band of light crosses the window diagonally while it lands.
        float d = (in_win.x + in_win.y) * 0.5;
        float travel = closing > 0.5 ? progress : 1.0 - progress;
        float centre = mix(-0.35, 1.35, 1.0 - travel);
        float band = exp(-pow((d - centre) / 0.14, 2.0));
        // Its edges glow, brightest at the start.
        vec2 to_edge = min(in_win, 1.0 - in_win) * win.zw * size;
        float edge = exp(-min(to_edge.x, to_edge.y) / 5.0);
        float inside = step(0.0, in_win.x) * step(in_win.x, 1.0) * step(0.0, in_win.y) * step(in_win.y, 1.0);
        float light = (band * 0.28 * sin(3.14159 * strength) + edge * 0.55 * strength) * inside;
        color.rgb += vec3(1.0, 0.98, 0.95) * light * color.a;
    } else {
        color = sample_tex(uv);
        // Fine grain over a soft cloud, so it gathers in patches rather than evenly.
        vec2 p = uv * size;
        float n = 0.6 * hash(floor(p / 2.0)) + 0.4 * value_noise(p / 48.0);
        float front = (1.0 - strength) * 1.2 - 0.1;
        float edge = front - n;
        float shown = smoothstep(0.0, 0.05, edge);
        float glow = smoothstep(-0.02, 0.02, edge) * (1.0 - smoothstep(0.02, 0.12, edge));
        color.rgb += vec3(0.85, 0.92, 1.0) * glow * strength * 0.9 * color.a;
        color *= shown;
    }

    color *= alpha;
    if (color.a <= 0.001)
        discard;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif
    gl_FragColor = color;
}
