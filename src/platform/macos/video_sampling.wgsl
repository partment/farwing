// Mac 上每張紋理只包含可見區域。旋轉已套用到 UV 和輸出尺寸。
fn texel(plane: texture_2d<f32>, xy: vec2<i32>, last: vec2<i32>) -> vec4<f32> {
    return textureLoad(plane, clamp(xy, vec2<i32>(0), last), 0);
}

// 縮小時依每個來源像素覆蓋的面積加權，避免細線消失或產生摩爾紋。
fn area_sample(plane: texture_2d<f32>, pixel: vec2<f32>, pitch: vec2<f32>) -> vec4<f32> {
    let lo = pixel * pitch;
    let hi = min((pixel + 1.0) * pitch, vec2<f32>(textureDimensions(plane)));
    var sum = vec4<f32>(0.0);
    for (var y = i32(lo.y); y < i32(ceil(hi.y)); y++) {
        let wy = min(f32(y + 1), hi.y) - max(f32(y), lo.y);
        for (var x = i32(lo.x); x < i32(ceil(hi.x)); x++) {
            let wx = min(f32(x + 1), hi.x) - max(f32(x), lo.x);
            sum += textureLoad(plane, vec2<i32>(x, y), 0) * (wx * wy);
        }
    }
    return sum / (pitch.x * pitch.y);
}

fn catmull_rom(t: f32) -> vec4<f32> {
    let t2 = t * t;
    let t3 = t2 * t;
    return 0.5 * vec4<f32>(
        -t + 2.0*t2 - t3, 2.0 - 5.0*t2 + 3.0*t3,
        t + 4.0*t2 - 3.0*t3, -t2 + t3
    );
}

fn sample_plane(plane: texture_2d<f32>, uv: vec2<f32>, luma: vec3<f32>) -> vec4<f32> {
    let size = vec2<f32>(textureDimensions(plane));
    let output = settings.output_size;
    let pixel = clamp(floor(uv * output), vec2<f32>(0.0), output - 1.0);
    if all(size == output) {
        return textureLoad(plane, vec2<i32>(pixel), 0);
    }
    let pitch = size / output;
    if any(pitch > vec2<f32>(1.0)) {
        return area_sample(plane, pixel, pitch);
    }

    // 放大時以像素中心為準，避免旋轉或浮點內插誤差造成左右筆畫粗細不一。
    let p = (pixel + 0.5) * pitch - 0.5;
    let base = vec2<i32>(floor(p));
    let last = vec2<i32>(size) - 1;
    let wx = catmull_rom(fract(p.x));
    let wy = catmull_rom(fract(p.y));
    var color = vec4<f32>(0.0);
    var low = vec4<f32>(1.0);
    var high = vec4<f32>(0.0);
    var mean = vec3<f32>(0.0);
    for (var i = 0; i < 4; i++) {
        let q = base + vec2<i32>(0, i - 1);
        let a = texel(plane, q + vec2<i32>(-1, 0), last);
        let b = texel(plane, q, last);
        let c = texel(plane, q + vec2<i32>(1, 0), last);
        let d = texel(plane, q + vec2<i32>(2, 0), last);
        color += (wx.x*a + wx.y*b + wx.z*c + wx.w*d) * wy[i];
        if i == 1 || i == 2 {
            low = min(low, min(b, c));
            high = max(high, max(b, c));
            mean += 0.25 * (b.rgb + c.rgb);
        }
    }
    // 只加強有對比的亮度邊緣，色度平面的 luma 為零。限制在相鄰四點的
    // 色彩範圍內，並將額外銳化限制在 8 位元的 4 階以內。
    let contrast = dot((high - low).rgb, luma);
    let gain = 0.10 * smoothstep(0.04, 0.22, contrast);
    let detail = clamp(gain * dot(color.rgb - mean, luma), -4.0/255.0, 4.0/255.0);
    return clamp(color + vec4<f32>(vec3<f32>(detail), 0.0), low, high);
}
