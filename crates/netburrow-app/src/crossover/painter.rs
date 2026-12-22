//! 将 egui 网格直接画进自上而下的 GDI 32 位像素缓冲区。
use std::{collections::HashMap, sync::Arc};

use eframe::egui::{
    self, Color32, ColorImage, Pos2, TextureFilter, TextureId, TextureOptions, TextureWrapMode, Vec2,
    epaint::{Primitive, Vertex, ViewportInPixels},
};

#[derive(Default)]
pub(super) struct Painter {
    pixels: Vec<u32>,
    textures: HashMap<TextureId, Texture>,
}

struct Texture {
    image: Arc<ColorImage>,
    options: TextureOptions,
}

impl Painter {
    pub(super) fn paint(
        &mut self,
        size: [usize; 2],
        pixels_per_point: f32,
        primitives: &[egui::ClippedPrimitive],
        textures: egui::TexturesDelta,
    ) -> &[u32] {
        for (id, delta) in textures.set {
            let egui::ImageData::Color(image) = delta.image;
            let options = delta.options;
            if let Some([x, y]) = delta.pos {
                // 字形按需加入图集，局部更新不能丢掉之前上传的字。
                let Some(texture) = self.textures.get_mut(&id) else { continue };
                let target = Arc::make_mut(&mut texture.image);
                let [w, h] = image.size;
                for row in 0..h {
                    let start = (y + row) * target.size[0] + x;
                    target.pixels[start..start + w].copy_from_slice(&image.pixels[row * w..(row + 1) * w]);
                }
                texture.options = options;
            } else if !image.size.contains(&0) {
                self.textures.insert(id, Texture { image, options });
            }
        }

        self.pixels.clear();
        self.pixels.resize(size[0] * size[1], 0);
        for clipped in primitives {
            let Primitive::Mesh(mesh) = &clipped.primitive else { continue };
            let Some(texture) = self.textures.get(&mesh.texture_id) else { continue };
            let clip = ViewportInPixels::from_points(&clipped.clip_rect, pixels_per_point, size.map(|n| n as u32));
            for indices in mesh.indices.as_chunks::<3>().0 {
                let vertices = indices.map(|i| {
                    let mut v = mesh.vertices[i as usize];
                    v.pos *= pixels_per_point;
                    v
                });
                texture.triangle(&mut self.pixels, size[0], &clip, vertices);
            }
        }
        for id in textures.free {
            self.textures.remove(&id);
        }
        &self.pixels
    }
}

impl Texture {
    fn triangle(&self, pixels: &mut [u32], stride: usize, clip: &ViewportInPixels, mut vertices: [Vertex; 3]) {
        vertices.sort_unstable_by(|a, b| a.pos.y.total_cmp(&b.pos.y));
        let [a, b, c] = vertices;
        let ab = b.pos - a.pos;
        let ac = c.pos - a.pos;
        let area = ab.x * ac.y - ab.y * ac.x;
        if area == 0.0 {
            return;
        }

        // 屏幕坐标每向右/下移动一个像素，顶点 b、c 的重心权重变化量。
        let dx = egui::vec2(ac.y, -ab.y) / area;
        let dy = egui::vec2(-ac.x, ab.x) / area;
        let texels = Vec2::from(self.image.size.map(|n| n as f32));
        let origin = a.uv.to_vec2() * texels;
        let uv_delta = |w: Vec2| ((b.uv - a.uv) * w.x + (c.uv - a.uv) * w.y) * texels;
        let uv_dx = uv_delta(dx);
        let uv_dy = uv_delta(dy);
        let filter = if uv_dx.length_sq().max(uv_dy.length_sq()) > 1.0 {
            self.options.minification
        } else {
            self.options.magnification
        };
        let flat = a.uv == b.uv && a.uv == c.uv;
        let uniform = a.color == b.color && a.color == c.color;
        let tint = if flat { self.sample(origin, filter) } else { Color32::WHITE };
        let solid = a.color * tint;

        // 所有边都从上往下求交，按像素中心取左闭右开、上闭下开区间。
        // 这样相邻三角形共用的斜边只混合一次，绕序相反也不会留下裂缝。
        let boundary = |v: f32| (v - 0.5).ceil() as i32;
        let top = boundary(a.pos.y).max(clip.top_px);
        let bottom = boundary(c.pos.y).min(clip.top_px + clip.height_px);
        for y in top..bottom {
            let cy = y as f32 + 0.5;
            let cross = |p: Pos2, q: Pos2| p.x + (q.x - p.x) * ((cy - p.y) / (q.y - p.y));
            let long = cross(a.pos, c.pos);
            let short = if cy < b.pos.y { cross(a.pos, b.pos) } else { cross(b.pos, c.pos) };
            let left = boundary(long.min(short)).max(clip.left_px);
            let right = boundary(long.max(short)).min(clip.left_px + clip.width_px);
            if left >= right {
                continue;
            }
            let row = y as usize * stride;
            let span = &mut pixels[row + left as usize..row + right as usize];
            if flat && uniform {
                if solid.a() == 255 {
                    span.fill(rgb(solid));
                } else {
                    for dst in span {
                        blend(dst, solid);
                    }
                }
                continue;
            }

            let sy = cy - a.pos.y;
            for (x, dst) in (left..right).zip(span) {
                let sx = x as f32 + 0.5 - a.pos.x;
                let color = if uniform {
                    a.color
                } else {
                    let w = dx * sx + dy * sy;
                    let channel = |i: usize| {
                        let base = a.color[i] as f32;
                        (base + (b.color[i] as f32 - base) * w.x + (c.color[i] as f32 - base) * w.y + 0.5) as u8
                    };
                    Color32::from_rgba_premultiplied(channel(0), channel(1), channel(2), channel(3))
                };
                let sample = if flat { tint } else { self.sample(origin + uv_dx * sx + uv_dy * sy, filter) };
                blend(dst, color * sample);
            }
        }
    }

    fn sample(&self, uv: Vec2, filter: TextureFilter) -> Color32 {
        let [w, h] = self.image.size;
        let pixels = &self.image.pixels;
        let wrap = |i: i32, size: usize| {
            let n = size as i32;
            let index = match self.options.wrap_mode {
                TextureWrapMode::ClampToEdge => i.clamp(0, n - 1),
                TextureWrapMode::Repeat => i.rem_euclid(n),
                TextureWrapMode::MirroredRepeat => {
                    let t = i.rem_euclid(2 * n);
                    t.min(2 * n - 1 - t)
                }
            };
            index as usize
        };
        if filter == TextureFilter::Nearest {
            return pixels[wrap(uv.y.floor() as i32, h) * w + wrap(uv.x.floor() as i32, w)];
        }

        // 纹素中心在半整数处，平铺边界的两个邻居需分别回绕。
        let p = uv - Vec2::splat(0.5);
        let base = p.floor();
        let fraction = p - base;
        let x = base.x as i32;
        let y = base.y as i32;
        let x0 = wrap(x, w);
        let x1 = wrap(x + 1, w);
        let row = |j| {
            let offset = wrap(j, h) * w;
            pixels[offset + x0].lerp_to_gamma(pixels[offset + x1], fraction.x)
        };
        row(y).lerp_to_gamma(row(y + 1), fraction.y)
    }
}

fn rgb(color: Color32) -> u32 {
    u32::from_be_bytes([0, color.r(), color.g(), color.b()])
}

fn blend(dst: &mut u32, src: Color32) {
    // egui 在 gamma 空间使用预乘颜色，不能再乘一遍透明度。
    if src.a() == 255 {
        *dst = rgb(src);
    } else if src != Color32::TRANSPARENT {
        let [_, r, g, b] = dst.to_be_bytes();
        *dst = rgb(Color32::from_rgb(r, g, b).blend(src));
    }
}
