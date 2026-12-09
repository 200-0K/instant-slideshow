//! Decoded pixels on the GPU.
//!
//! Textures keep the decoder's channel count (grey, RGB or RGBA) so a
//! greyscale scan costs a third of an RGB one.  Images are drawn through
//! egui as textured meshes, so they need registering with its painter.

use glow::HasContext;

use crate::media::still::Pixels;

use super::gfx::Gfx;

pub struct Texture {
    pub id: egui::TextureId,
    pub size: (u32, u32),
    pub bytes: usize,
}

impl Texture {
    /// Upload `px`.  `mipmaps` makes it look right when shown smaller than
    /// its size (zoomed out, a small window); animation frames skip it.
    pub fn upload(gfx: &mut Gfx, px: &Pixels, mipmaps: bool) -> Texture {
        let gl = &gfx.gl;
        let (ifmt, fmt) = match px.channels {
            1 => (glow::R8, glow::RED),
            3 => (glow::RGB8, glow::RGB),
            _ => (glow::RGBA8, glow::RGBA),
        };
        // SAFETY: a fresh texture on the current context; `data` holds
        // width*height*channels bytes, rows tightly packed (alignment 1).
        let tex = unsafe {
            let tex = gl.create_texture().expect("creating a texture");
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                ifmt as i32,
                px.width as i32,
                px.height as i32,
                0,
                fmt,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&px.data)),
            );
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            if px.channels == 1 {
                for c in [glow::TEXTURE_SWIZZLE_G, glow::TEXTURE_SWIZZLE_B] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, c, glow::RED as i32);
                }
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_SWIZZLE_A, glow::ONE as i32);
            }
            let min = if mipmaps {
                gl.generate_mipmap(glow::TEXTURE_2D);
                glow::LINEAR_MIPMAP_LINEAR
            } else {
                glow::LINEAR
            };
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, min as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.bind_texture(glow::TEXTURE_2D, None);
            tex
        };
        let bytes = px.bytes() + if mipmaps { px.bytes() / 3 } else { 0 };
        Texture { id: gfx.painter.register_native_texture(tex), size: (px.width, px.height), bytes }
    }

    pub fn free(self, gfx: &mut Gfx) {
        gfx.painter.free_texture(self.id);
    }
}

/// Textures that outlive the frame they were made for (decoded slides kept
/// for going back, prefetched slides) have to be freed on the GL thread, so
/// whoever drops them hands them here.
#[derive(Default)]
pub struct Graveyard(Vec<Texture>);

impl Graveyard {
    pub fn bury(&mut self, t: Texture) {
        self.0.push(t);
    }

    pub fn clear(&mut self, gfx: &mut Gfx) {
        for t in self.0.drain(..) {
            t.free(gfx);
        }
    }
}
