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

// 0 full blur, 1 settled.
uniform float progress;
// Texture size in pixels.
uniform vec2 size;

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
    vec4 color = settle(uv, strength);

    color *= alpha;
    if (color.a <= 0.001)
        discard;

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif
    gl_FragColor = color;
}
