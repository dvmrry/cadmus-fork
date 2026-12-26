use super::blit::{ColorTiles, PixelOrder, Surface, margins};
use super::linuxfb_sys::*;
use super::mxcfb_sys::*;
use super::transform::*;
use super::{Framebuffer, PageImage, Pixmap, ToneCurve, UpdateMode, has_contrast, tone_curve};
use crate::color::Color;
use crate::device::linux::sys::{fb_fix_screeninfo, fb_var_screeninfo};
use crate::geom::{Point, Rectangle};
use anyhow::{Context, Error};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::ops::Drop;
#[cfg(feature = "bench")]
use std::os::raw::c_int;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;
use std::slice;
use std::sync::Arc;
use tracing::{error, info};

impl From<Rectangle> for mxcfb_rect {
    fn from(rect: Rectangle) -> mxcfb_rect {
        mxcfb_rect {
            top: rect.min.y as u32,
            left: rect.min.x as u32,
            width: rect.width(),
            height: rect.height(),
        }
    }
}

impl From<Rectangle> for hwtcon_rect {
    fn from(rect: Rectangle) -> hwtcon_rect {
        hwtcon_rect {
            top: rect.min.y as u32,
            left: rect.min.x as u32,
            width: rect.width(),
            height: rect.height(),
        }
    }
}

type SetPixelRgb = fn(&mut KoboFramebuffer1, u32, u32, [u8; 3]);
type GetPixelRgb = fn(&KoboFramebuffer1, u32, u32) -> [u8; 3];
type AsRgb = fn(&KoboFramebuffer1) -> Vec<u8>;

pub struct KoboFramebuffer1 {
    file: Arc<File>,
    frame: *mut libc::c_void,
    frame_size: libc::size_t,
    token: u32,
    flags: u32,
    monochrome: bool,
    dithered: bool,
    inverted: bool,
    transform: ColorTransform,
    set_pixel_rgb: SetPixelRgb,
    get_pixel_rgb: GetPixelRgb,
    as_rgb: AsRgb,
    red_index: usize,
    green_index: usize,
    blue_index: usize,
    bytes_per_pixel: u8,
    var_info: fb_var_screeninfo,
    fix_info: fb_fix_screeninfo,
    mark: u8,
    color_samples: usize,
    model: crate::device::kobo::Model,
    color_tiles: ColorTiles,
}

unsafe impl Send for KoboFramebuffer1 {}

impl KoboFramebuffer1 {
    pub fn new<P: AsRef<Path>>(
        path: P,
        mark: u8,
        color_samples: usize,
        model: crate::device::kobo::Model,
    ) -> Result<KoboFramebuffer1, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| {
                format!("can't open framebuffer device {}", path.as_ref().display())
            })?;

        let var_info = var_screen_info(&file)?;
        let fix_info = fix_screen_info(&file)?;

        assert_eq!(var_info.bits_per_pixel % 8, 0);

        let bytes_per_pixel = var_info.bits_per_pixel / 8;
        let frame_size = (var_info.yres * fix_info.line_length) as libc::size_t;

        let frame = unsafe {
            libc::mmap(
                ptr::null_mut(),
                fix_info.smem_len as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };

        if frame == libc::MAP_FAILED {
            Err(Error::from(io::Error::last_os_error()).context("can't map memory"))
        } else {
            let (set_pixel_rgb, get_pixel_rgb, as_rgb): (SetPixelRgb, GetPixelRgb, AsRgb) =
                if var_info.bits_per_pixel > 16 {
                    (set_pixel_rgb_32, get_pixel_rgb_32, as_rgb_32)
                } else if var_info.bits_per_pixel > 8 {
                    (set_pixel_rgb_16, get_pixel_rgb_16, as_rgb_16)
                } else {
                    (set_pixel_rgb_8, get_pixel_rgb_8, as_rgb_8)
                };
            let red_index = if var_info.red.offset > 0 { 2 } else { 0 };
            Ok(KoboFramebuffer1 {
                file: Arc::new(file),
                frame,
                frame_size,
                token: 1,
                flags: 0,
                monochrome: false,
                dithered: false,
                inverted: false,
                transform: transform_identity,
                set_pixel_rgb,
                get_pixel_rgb,
                as_rgb,
                red_index,
                green_index: 1,
                blue_index: 2 - red_index,
                bytes_per_pixel: bytes_per_pixel as u8,
                var_info,
                fix_info,
                mark,
                color_samples,
                model,
                color_tiles: ColorTiles::new(var_info.xres, var_info.yres),
            })
        }
    }

    /// Builds a 32-bit framebuffer over anonymous memory, for tests and benchmarks.
    ///
    /// Drawing runs the same code as on the panel. Updates fail, because no
    /// driver is attached.
    #[cfg(any(test, feature = "bench"))]
    pub fn in_memory(
        width: u32,
        height: u32,
        mark: u8,
        color_samples: usize,
    ) -> Result<KoboFramebuffer1, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")?;
        let mut var_info = fb_var_screeninfo {
            xres: width,
            yres: height,
            xres_virtual: width,
            yres_virtual: height,
            bits_per_pixel: 32,
            ..Default::default()
        };
        var_info.red.offset = 16;
        let fix_info = fb_fix_screeninfo {
            line_length: 4 * width,
            smem_len: 4 * width * height,
            ..Default::default()
        };
        let frame_size = fix_info.smem_len as libc::size_t;
        let frame = unsafe {
            libc::mmap(
                ptr::null_mut(),
                frame_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if frame == libc::MAP_FAILED {
            return Err(Error::from(io::Error::last_os_error()).context("can't map memory"));
        }
        Ok(KoboFramebuffer1 {
            file: Arc::new(file),
            frame,
            frame_size,
            token: 1,
            flags: 0,
            monochrome: false,
            dithered: false,
            inverted: false,
            transform: transform_identity,
            set_pixel_rgb: set_pixel_rgb_32,
            get_pixel_rgb: get_pixel_rgb_32,
            as_rgb: as_rgb_32,
            red_index: 2,
            green_index: 1,
            blue_index: 0,
            bytes_per_pixel: 4,
            var_info,
            fix_info,
            mark,
            color_samples,
            model: crate::device::kobo::Model::LibraColour,
            color_tiles: ColorTiles::new(width, height),
        })
    }

    /// Seeds the next update marker with a per-invocation baseline for benchmarks.
    ///
    /// Using a fresh baseline keeps markers from earlier runs or other writers
    /// from colliding with the records produced by the current benchmark run.
    #[cfg(feature = "bench")]
    pub fn set_next_marker(&mut self, token: u32) {
        self.token = token;
    }

    fn as_bytes(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.frame as *const u8, self.frame_size) }
    }

    fn refresh_var_info(&mut self) -> Result<(), Error> {
        self.var_info = var_screen_info(&self.file)?;
        self.forget_colors();
        Ok(())
    }

    /// Treats the whole screen as colored again, for example after a rotation
    /// moved pixels around.
    fn forget_colors(&mut self) {
        self.color_tiles = ColorTiles::new(self.var_info.xres, self.var_info.yres);
    }

    /// The visible frame as rows of 32-bit pixels.
    ///
    /// Returns `None` when the pixel format is different or when a software
    /// transform has to see each pixel's coordinates.
    fn surface(&mut self) -> Option<Surface<'_>> {
        if self.bytes_per_pixel != 4 || self.mark < 7 {
            return None;
        }
        let offset = self.var_info.yoffset as usize * self.fix_info.line_length as usize
            + self.var_info.xoffset as usize * self.bytes_per_pixel as usize;
        let length = (self.fix_info.smem_len as usize).checked_sub(offset)?;
        let data =
            unsafe { slice::from_raw_parts_mut((self.frame as *mut u8).add(offset), length) };
        let order = if self.red_index == 0 {
            PixelOrder::Rgbx
        } else {
            PixelOrder::Bgrx
        };
        Some(Surface::new(
            data,
            self.fix_info.line_length as usize,
            self.var_info.xres,
            self.var_info.yres,
            order,
        ))
    }

    /// Whether the panel would run color processing for nothing on `rect`.
    fn is_gray_on_color_panel(&self, rect: &Rectangle) -> bool {
        self.mark >= 11 && self.color_samples > 1 && !self.color_tiles.any(rect)
    }
}

fn is_gray([red, green, blue]: [u8; 3]) -> bool {
    red == green && green == blue
}

#[async_trait::async_trait(?Send)]
impl Framebuffer for KoboFramebuffer1 {
    fn set_pixel(&mut self, x: u32, y: u32, color: Color) {
        let rgb = (self.transform)(x, y, color).rgb();
        if !is_gray(rgb) {
            self.color_tiles.mark_pixel(x, y);
        }
        (self.set_pixel_rgb)(self, x, y, rgb);
    }

    fn set_blended_pixel(&mut self, x: u32, y: u32, color: Color, alpha: f32) {
        if alpha >= 1.0 {
            self.set_pixel(x, y, color);
            return;
        }
        let background = Color::from_rgb(&(self.get_pixel_rgb)(self, x, y));
        let interp = background.lerp(color, alpha);
        let rgb = (self.transform)(x, y, interp).rgb();
        if !is_gray(rgb) {
            self.color_tiles.mark_pixel(x, y);
        }
        (self.set_pixel_rgb)(self, x, y, rgb);
    }

    fn draw_rectangle(&mut self, rect: &Rectangle, color: Color) {
        let Some(mut surface) = self.surface() else {
            draw_rectangle_by_pixel(self, rect, color);
            return;
        };
        surface.fill(rect, color);
        if is_gray(color.rgb()) {
            self.color_tiles.clear(rect);
        } else {
            self.color_tiles.mark(rect);
        }
    }

    fn draw_pixmap(&mut self, pixmap: &Pixmap, pt: Point) {
        self.draw_framed_pixmap(pixmap, &pixmap.rect(), pt);
    }

    fn draw_framed_pixmap(&mut self, pixmap: &Pixmap, rect: &Rectangle, pt: Point) {
        self.draw_framed_pixmap_contrast(pixmap, rect, pt, 1.0, 0.0);
    }

    fn draw_framed_pixmap_contrast(
        &mut self,
        pixmap: &Pixmap,
        rect: &Rectangle,
        pt: Point,
        exponent: f32,
        gray: f32,
    ) {
        let curve = has_contrast(exponent).then(|| tone_curve(exponent, gray));
        let Some(mut surface) = self.surface() else {
            draw_pixmap_by_pixel(self, pixmap, rect, pt, curve.as_ref());
            return;
        };
        let Some(target) = surface.draw_pixmap(pixmap, rect, pt, curve.as_ref()) else {
            return;
        };
        if pixmap.is_grayscale() {
            self.color_tiles.clear(&target);
        } else {
            self.color_tiles.mark(&target);
        }
    }

    fn draw_page(&mut self, rect: &Rectangle, background: Color, page: &PageImage) {
        let target = page.frame - page.frame.min + page.position;
        let covered = target.intersection(rect);
        match covered {
            Some(covered) if self.surface().is_some() && covered == target => {
                for margin in margins(rect, &covered) {
                    self.draw_rectangle(&margin, background);
                }
            }
            _ => self.draw_rectangle(rect, background),
        }
        self.draw_framed_pixmap_contrast(
            page.pixmap,
            &page.frame,
            page.position,
            page.contrast_exponent,
            page.contrast_gray,
        );
        if is_gray(background.rgb()) && page.pixmap.is_grayscale() {
            self.color_tiles.clear(rect);
        }
    }

    fn invert_region(&mut self, rect: &Rectangle) {
        if let Some(mut surface) = self.surface() {
            surface.invert(rect);
            return;
        }
        for y in rect.min.y..rect.max.y {
            for x in rect.min.x..rect.max.x {
                let rgb = (self.get_pixel_rgb)(self, x as u32, y as u32);
                let color = [255 - rgb[0], 255 - rgb[1], 255 - rgb[2]];
                (self.set_pixel_rgb)(self, x as u32, y as u32, color);
            }
        }
    }

    fn shift_region(&mut self, rect: &Rectangle, drift: u8) {
        if let Some(mut surface) = self.surface() {
            surface.shift(rect, drift);
            return;
        }
        for y in rect.min.y..rect.max.y {
            for x in rect.min.x..rect.max.x {
                let rgb = (self.get_pixel_rgb)(self, x as u32, y as u32);
                let color = [
                    rgb[0].saturating_sub(drift),
                    rgb[1].saturating_sub(drift),
                    rgb[2].saturating_sub(drift),
                ];
                (self.set_pixel_rgb)(self, x as u32, y as u32, color);
            }
        }
    }

    // Tell the driver that the screen needs to be redrawn.
    fn update(&mut self, rect: &Rectangle, mode: UpdateMode) -> Result<u32, Error> {
        let update_marker = self.token;
        let mark = self.mark;
        let color_samples = self.color_samples;
        let mut flags = self.flags;
        let mut monochrome = self.monochrome;
        let mut dithered = self.dithered;
        let gray_on_color_panel = self.is_gray_on_color_panel(rect);
        let color_waveforms = mark >= 12 && color_samples > 1 && !gray_on_color_panel;

        if gray_on_color_panel {
            flags |= HWTCON_FLAG_CFA_SKIP;
        }

        let (update_mode, mut waveform_mode) = match mode {
            UpdateMode::Gui => (UPDATE_MODE_PARTIAL, WAVEFORM_MODE_AUTO),
            UpdateMode::Partial => {
                if color_waveforms && dithered {
                    (UPDATE_MODE_FULL, HWTCON_WAVEFORM_MODE_GLRC16)
                } else if mark >= 11 {
                    (UPDATE_MODE_PARTIAL, HWTCON_WAVEFORM_MODE_GLR16)
                } else if mark >= 7 {
                    (UPDATE_MODE_PARTIAL, NTX_WFM_MODE_GLR16)
                } else if self.model == crate::device::kobo::Model::Aura {
                    flags |= EPDC_FLAG_USE_AAD;
                    (UPDATE_MODE_FULL, NTX_WFM_MODE_GLD16)
                } else {
                    (UPDATE_MODE_PARTIAL, WAVEFORM_MODE_AUTO)
                }
            }
            UpdateMode::Full => {
                monochrome = false;
                if color_waveforms && dithered {
                    (UPDATE_MODE_FULL, HWTCON_WAVEFORM_MODE_GCC16)
                } else {
                    (UPDATE_MODE_FULL, NTX_WFM_MODE_GC16)
                }
            }
            UpdateMode::Fast => {
                if mark >= 11 {
                    (UPDATE_MODE_PARTIAL, HWTCON_WAVEFORM_MODE_A2)
                } else {
                    (UPDATE_MODE_PARTIAL, NTX_WFM_MODE_A2)
                }
            }
            UpdateMode::FastMono => {
                if mark >= 11 {
                    flags |= HWTCON_FLAG_FORCE_A2_OUTPUT;
                    (UPDATE_MODE_PARTIAL, HWTCON_WAVEFORM_MODE_A2)
                } else {
                    flags |= EPDC_FLAG_FORCE_MONOCHROME;
                    (UPDATE_MODE_PARTIAL, NTX_WFM_MODE_A2)
                }
            }
        };

        if monochrome {
            if mark >= 11 {
                if waveform_mode != HWTCON_WAVEFORM_MODE_A2 {
                    waveform_mode = NTX_WFM_MODE_DU;
                    dithered = true;
                }
            } else if mark >= 7 {
                if waveform_mode != NTX_WFM_MODE_A2 {
                    waveform_mode = NTX_WFM_MODE_DU;
                    dithered = true;
                }
            } else {
                waveform_mode = NTX_WFM_MODE_A2;
            }
        }

        if self.inverted {
            if mark >= 11 {
                if waveform_mode == HWTCON_WAVEFORM_MODE_GLR16 {
                    waveform_mode = HWTCON_WAVEFORM_MODE_GLKW16;
                } else if waveform_mode == NTX_WFM_MODE_GC16 {
                    waveform_mode = HWTCON_WAVEFORM_MODE_GCK16;
                }
            } else if mark >= 9 {
                if waveform_mode == NTX_WFM_MODE_GLR16 {
                    waveform_mode = NTX_WFM_MODE_GLKW16;
                } else if waveform_mode == NTX_WFM_MODE_GC16 {
                    waveform_mode = NTX_WFM_MODE_GCK16;
                }
            }
        }

        let result = if mark >= 11 {
            let mut dither_mode: libc::c_int = 0;

            if dithered {
                flags |= HWTCON_FLAG_USE_DITHERING;
                if monochrome {
                    dither_mode = HWTCON_FLAG_USE_DITHERING_Y8_Y1_S as libc::c_int;
                } else {
                    dither_mode = HWTCON_FLAG_USE_DITHERING_Y8_Y4_S as libc::c_int;
                }
            }

            let update_data = hwtcon_update_data {
                update_region: (*rect).into(),
                waveform_mode,
                update_mode,
                update_marker,
                flags,
                dither_mode,
            };
            unsafe { send_update_v3(self.file.as_raw_fd(), &update_data) }
        } else if mark >= 7 {
            let mut quant_bit = 0;
            let mut dither_mode = EPDC_FLAG_USE_DITHERING_PASSTHROUGH as libc::c_int;

            if dithered {
                if monochrome {
                    flags |= EPDC_FLAG_USE_DITHERING_Y1;
                } else if mode == UpdateMode::Partial || mode == UpdateMode::Full {
                    dither_mode = EPDC_FLAG_USE_DITHERING_ORDERED as libc::c_int;
                    quant_bit = 7;
                }
            }

            let update_data = mxcfb_update_data {
                update_region: (*rect).into(),
                waveform_mode,
                update_mode,
                update_marker,
                temp: TEMP_USE_AMBIENT,
                flags,
                dither_mode,
                quant_bit,
                alt_buffer_data: mxcfb_alt_buffer_data::default(),
            };
            unsafe { send_update_v2(self.file.as_raw_fd(), &update_data) }
        } else {
            if monochrome && !dithered {
                flags |= EPDC_FLAG_FORCE_MONOCHROME;
            }

            let update_data = mxcfb_update_data_v1_ntx {
                update_region: (*rect).into(),
                waveform_mode,
                update_mode,
                update_marker,
                temp: TEMP_USE_AMBIENT,
                flags,
                alt_buffer_data: mxcfb_alt_buffer_data_ntx::default(),
            };
            unsafe { send_update_v1(self.file.as_raw_fd(), &update_data) }
        };

        match result {
            Err(e) => Err(Error::from(e).context("can't send framebuffer update")),
            _ => {
                self.token = self.token.wrapping_add(1);
                Ok(update_marker)
            }
        }
    }

    /// Waits for a specific update to complete on a shared driver handle.
    async fn wait(&self, token: u32) -> Result<i32, Error> {
        let file = Arc::clone(&self.file);
        let mark = self.mark;
        crate::runtime::spawn_blocking(move || {
            let result = if mark >= 7 {
                let mut marker_data = mxcfb_update_marker_data {
                    update_marker: token,
                    collision_test: 0,
                };
                unsafe { wait_for_update_v2(file.as_raw_fd(), &mut marker_data) }
            } else {
                unsafe { wait_for_update_v1(file.as_raw_fd(), &token) }
            };
            result.context("can't wait for framebuffer update")
        })
        .await
        .map_err(Error::new)?
    }

    /// Submits a hwtcon update with caller-chosen waveform, dither mode and flags.
    #[cfg(feature = "bench")]
    fn send_update_raw(
        &mut self,
        rect: &Rectangle,
        waveform: u32,
        dither: u32,
        flags: u32,
    ) -> Result<u32, Error> {
        let mark = self.mark;
        if mark < 11 {
            return Err(anyhow::anyhow!(
                "raw hwtcon updates need mark 11 or newer, device is mark {mark}"
            ));
        }
        let update_marker = self.token;
        let update_mode = match waveform {
            NTX_WFM_MODE_GC16 | HWTCON_WAVEFORM_MODE_GCC16 => UPDATE_MODE_FULL,
            _ => UPDATE_MODE_PARTIAL,
        };
        let update_data = hwtcon_update_data {
            update_region: (*rect).into(),
            waveform_mode: waveform,
            update_mode,
            update_marker,
            flags,
            dither_mode: c_int::try_from(dither).context("dithering mode exceeds c_int range")?,
        };
        let result = unsafe { send_update_v3(self.file.as_raw_fd(), &update_data) };
        result.context("can't send raw framebuffer update")?;
        self.token = self.token.wrapping_add(1);
        Ok(update_marker)
    }

    /// Waits until the hwtcon driver has accepted the update identified by `token`.
    #[cfg(feature = "bench")]
    async fn wait_for_submission(&self, token: u32) -> Result<(), Error> {
        let mark = self.mark;
        if mark < 11 {
            return Err(anyhow::anyhow!(
                "update submission tracking needs mark 11 or newer, device is mark {mark}"
            ));
        }
        let file = Arc::clone(&self.file);
        crate::runtime::spawn_blocking(move || {
            let result = unsafe { wait_for_update_submission(file.as_raw_fd(), &token) };
            result.context("can't wait for framebuffer update submission")?;
            Ok(())
        })
        .await
        .map_err(Error::new)?
    }

    #[cfg(feature = "bench")]
    fn bits_per_pixel(&self) -> u32 {
        self.var_info.bits_per_pixel
    }

    fn save(&self, path: &str) -> Result<(), Error> {
        let (width, height) = self.dims();
        let file =
            File::create(path).with_context(|| format!("can't create output file {}", path))?;
        let mut encoder = png::Encoder::new(file, width, height);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder
            .write_header()
            .with_context(|| format!("can't write PNG header for {}", path))?;
        writer
            .write_image_data(&(self.as_rgb)(self))
            .with_context(|| format!("can't write PNG data to {}", path))?;
        Ok(())
    }

    #[inline]
    fn rotation(&self) -> i8 {
        self.var_info.rotate as i8
    }

    fn refresh_from_kernel(&mut self) {
        if let Err(error) = self.refresh_var_info() {
            error!(error = %error, "failed to refresh KoboFramebuffer1 from kernel");
        }
    }

    fn set_rotation(&mut self, n: i8) -> Result<(u32, u32), Error> {
        self.var_info = var_screen_info(&self.file)?;
        let read_rotation = self.rotation();

        // On the Aura H₂O, the first ioctl call will succeed but have no effect,
        // if (n - m).abs() % 2 == 1, where m is the previously written value.
        // In order for the call to have an effect, we need to write an intermediate
        // value: (n+1)%4.
        for (i, v) in [n, (n + 1) % 4, n].iter().enumerate() {
            self.var_info.rotate = *v as u32;

            let result =
                unsafe { write_variable_screen_info(self.file.as_raw_fd(), &self.var_info) };

            if let Err(e) = result {
                return Err(Error::from(e).context("can't set variable screen info"));
            }

            self.var_info = var_screen_info(&self.file)?;

            // If the first call changed the rotation value, we can exit the loop.
            if i == 0 && read_rotation != self.rotation() {
                break;
            }
        }

        self.fix_info = fix_screen_info(&self.file)?;
        self.frame_size = (self.var_info.yres * self.fix_info.line_length) as libc::size_t;
        self.forget_colors();

        info!(
            "Framebuffer rotation: {} -> {}.",
            read_rotation,
            self.rotation()
        );

        Ok((self.var_info.xres, self.var_info.yres))
    }

    fn set_inverted(&mut self, enable: bool) {
        if self.inverted == enable {
            return;
        }
        self.inverted = enable;
        if self.mark < 11 {
            if enable {
                self.flags |= EPDC_FLAG_ENABLE_INVERSION;
            } else {
                self.flags &= !EPDC_FLAG_ENABLE_INVERSION;
            }
        } else {
            OpenOptions::new()
                .read(false)
                .write(true)
                .open("/proc/hwtcon/cmd")
                .and_then(|mut file| {
                    file.write_all(if enable {
                        b"night_mode 4"
                    } else {
                        b"night_mode 0"
                    })
                })
                .map_err(|e| error!("Failed to invert colors: {:#?}", e))
                .ok();
        }
    }

    fn inverted(&self) -> bool {
        self.inverted
    }

    fn set_monochrome(&mut self, enable: bool) {
        self.monochrome = enable;
    }

    fn monochrome(&self) -> bool {
        self.monochrome
    }

    fn set_dithered(&mut self, enable: bool) {
        if enable == self.dithered {
            return;
        }

        self.dithered = enable;

        if self.mark < 7 {
            if enable {
                self.transform = transform_dither_g16;
            } else {
                self.transform = transform_identity;
            }
        }
    }

    fn dithered(&self) -> bool {
        self.dithered
    }

    fn width(&self) -> u32 {
        self.var_info.xres
    }

    fn height(&self) -> u32 {
        self.var_info.yres
    }
}

impl Drop for KoboFramebuffer1 {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.frame, self.fix_info.smem_len as usize);
        }
    }
}

fn draw_rectangle_by_pixel(fb: &mut KoboFramebuffer1, rect: &Rectangle, color: Color) {
    for y in rect.min.y..rect.max.y {
        for x in rect.min.x..rect.max.x {
            fb.set_pixel(x as u32, y as u32, color);
        }
    }
}

fn draw_pixmap_by_pixel(
    fb: &mut KoboFramebuffer1,
    pixmap: &Pixmap,
    rect: &Rectangle,
    pt: Point,
    curve: Option<&ToneCurve>,
) {
    for y in rect.min.y..rect.max.y {
        for x in rect.min.x..rect.max.x {
            let color = pixmap.get_pixel(x as u32, y as u32);
            let color = match curve {
                Some(curve) => color.apply(|level| curve[level as usize]),
                None => color,
            };
            let target = pt!(x, y) - rect.min + pt;
            fb.set_pixel(target.x as u32, target.y as u32, color);
        }
    }
}

fn set_pixel_rgb_8(fb: &mut KoboFramebuffer1, x: u32, y: u32, rgb: [u8; 3]) {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);

    debug_assert!(addr < fb.frame_size as isize);

    unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        *spot = rgb[0];
    }
}

fn set_pixel_rgb_16(fb: &mut KoboFramebuffer1, x: u32, y: u32, rgb: [u8; 3]) {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);

    debug_assert!(addr < fb.frame_size as isize);

    unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        *spot.offset(0) = rgb[2] >> 3 | (rgb[1] & 0b0001_1100) << 3;
        *spot.offset(1) = (rgb[0] & 0b1111_1000) | rgb[1] >> 5;
    }
}

fn set_pixel_rgb_32(fb: &mut KoboFramebuffer1, x: u32, y: u32, rgb: [u8; 3]) {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);

    debug_assert!(addr < fb.frame_size as isize);

    unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        *spot.offset(0) = rgb[fb.red_index];
        *spot.offset(1) = rgb[fb.green_index];
        *spot.offset(2) = rgb[fb.blue_index];
        // *spot.offset(3) = 0xFF;
    }
}

fn get_pixel_rgb_8(fb: &KoboFramebuffer1, x: u32, y: u32) -> [u8; 3] {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);
    let gray = unsafe { *(fb.frame.offset(addr) as *const u8) };
    [gray, gray, gray]
}

fn get_pixel_rgb_16(fb: &KoboFramebuffer1, x: u32, y: u32) -> [u8; 3] {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);
    let pair = unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        [*spot.offset(0), *spot.offset(1)]
    };
    let red = pair[1] & 0b1111_1000;
    let green = ((pair[1] & 0b0000_0111) << 5) | ((pair[0] & 0b1110_0000) >> 3);
    let blue = (pair[0] & 0b0001_1111) << 3;
    [red, green, blue]
}

fn get_pixel_rgb_32(fb: &KoboFramebuffer1, x: u32, y: u32) -> [u8; 3] {
    let addr = (fb.var_info.xoffset as isize + x as isize) * (fb.bytes_per_pixel as isize)
        + (fb.var_info.yoffset as isize + y as isize) * (fb.fix_info.line_length as isize);
    unsafe {
        let spot = fb.frame.offset(addr) as *mut u8;
        [
            *spot.offset(fb.red_index as isize),
            *spot.offset(fb.green_index as isize),
            *spot.offset(fb.blue_index as isize),
        ]
    }
}

fn as_rgb_8(fb: &KoboFramebuffer1) -> Vec<u8> {
    let (width, height) = fb.dims();
    let mut rgb888 = Vec::with_capacity((width * height * 3) as usize);
    let rgb8 = fb.as_bytes();
    let virtual_width = fb.var_info.xres_virtual as usize;
    for (_, &gray) in rgb8
        .iter()
        .take(height as usize * virtual_width)
        .enumerate()
        .filter(|&(i, _)| i % virtual_width < width as usize)
    {
        rgb888.extend_from_slice(&[gray, gray, gray]);
    }
    rgb888
}

fn as_rgb_16(fb: &KoboFramebuffer1) -> Vec<u8> {
    let (width, height) = fb.dims();
    let mut rgb888 = Vec::with_capacity((width * height * 3) as usize);
    let rgb565 = fb.as_bytes();
    let virtual_width = fb.var_info.xres_virtual as usize;
    for (_, pair) in rgb565
        .chunks(2)
        .take(height as usize * virtual_width)
        .enumerate()
        .filter(|&(i, _)| i % virtual_width < width as usize)
    {
        let red = pair[1] & 0b1111_1000;
        let green = ((pair[1] & 0b0000_0111) << 5) | ((pair[0] & 0b1110_0000) >> 3);
        let blue = (pair[0] & 0b0001_1111) << 3;
        rgb888.extend_from_slice(&[red, green, blue]);
    }
    rgb888
}

fn as_rgb_32(fb: &KoboFramebuffer1) -> Vec<u8> {
    let (width, height) = fb.dims();
    let mut rgb888 = Vec::with_capacity((width * height * 3) as usize);
    let data = fb.as_bytes();
    let virtual_width = fb.var_info.xres_virtual as usize;
    for (_, color) in data
        .chunks(4)
        .take(height as usize * virtual_width)
        .enumerate()
        .filter(|&(i, _)| i % virtual_width < width as usize)
    {
        let red = color[fb.red_index];
        let green = color[fb.green_index];
        let blue = color[fb.blue_index];
        rgb888.extend_from_slice(&[red, green, blue]);
    }
    rgb888
}
