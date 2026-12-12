use wgpu::util::DeviceExt;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AspectMode {
    #[default]
    Fit,
    Fill,
    Stretch,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Rotation {
    #[default]
    None,
    Clockwise90,
    Clockwise180,
    Clockwise270,
}

pub(super) fn transform(
    video_size: (u32, u32),
    window_aspect: f32,
    mode: AspectMode,
    rotation: Rotation,
) -> glam::Mat4 {
    let (size, radians) = match rotation {
        Rotation::None => (video_size, 0.0),
        Rotation::Clockwise90 => ((video_size.1, video_size.0), -std::f32::consts::FRAC_PI_2),
        Rotation::Clockwise180 => (video_size, -std::f32::consts::PI),
        Rotation::Clockwise270 => ((video_size.1, video_size.0), std::f32::consts::FRAC_PI_2),
    };
    let (sx, sy) = scale(size, window_aspect, mode);
    glam::Mat4::from_scale(glam::Vec3::new(sx, sy, 1.0)) * glam::Mat4::from_rotation_z(radians)
}

pub(super) fn scale(video_size: (u32, u32), window_aspect: f32, mode: AspectMode) -> (f32, f32) {
    let (width, height) = video_size;
    if width == 0 || height == 0 || window_aspect <= 0.0 || mode == AspectMode::Stretch {
        return (1.0, 1.0);
    }
    let video_aspect = width as f32 / height as f32;
    match mode {
        AspectMode::Fit => (
            (video_aspect / window_aspect).min(1.0),
            (window_aspect / video_aspect).min(1.0),
        ),
        AspectMode::Fill => (
            (video_aspect / window_aspect).max(1.0),
            (window_aspect / video_aspect).max(1.0),
        ),
        AspectMode::Stretch => (1.0, 1.0),
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct QuadVertex {
    pub position: [f32; 2],
    pub uv: [f32; 2],
}

impl QuadVertex {
    pub fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 8,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x2,
                },
            ],
        }
    }
}

pub struct Quad {
    pub vertex_buffer: wgpu::Buffer,
    pub index_buffer: wgpu::Buffer,
    pub index_count: u32,
}

impl Quad {
    /// Fullscreen quad in NDC space (-1..1).
    pub fn new(device: &wgpu::Device) -> Self {
        let vertices = vec![
            QuadVertex {
                position: [-1.0, -1.0],
                uv: [0.0, 1.0],
            }, // bottom-left
            QuadVertex {
                position: [1.0, -1.0],
                uv: [1.0, 1.0],
            }, // bottom-right
            QuadVertex {
                position: [-1.0, 1.0],
                uv: [0.0, 0.0],
            }, // top-left
            QuadVertex {
                position: [1.0, 1.0],
                uv: [1.0, 0.0],
            }, // top-right
        ];
        let indices: [u32; 6] = [0, 1, 2, 1, 3, 2];

        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Quad VB"),
            contents: bytemuck::cast_slice(&vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Quad IB"),
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        Self {
            vertex_buffer,
            index_buffer,
            index_count: indices.len() as u32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_modes_fit_crop_or_stretch() {
        assert_eq!(scale((4, 3), 16.0 / 9.0, AspectMode::Fit), (0.75, 1.0));
        let fill = scale((4, 3), 16.0 / 9.0, AspectMode::Fill);
        assert_eq!(fill.0, 1.0);
        assert!((fill.1 - 4.0 / 3.0).abs() < 0.0001);
        assert_eq!(scale((4, 3), 16.0 / 9.0, AspectMode::Stretch), (1.0, 1.0));
        assert_eq!(scale((0, 0), 0.0, AspectMode::Fill), (1.0, 1.0));
    }

    #[test]
    fn rotation_preserves_orientation_and_rotated_aspect() {
        let aspect = 16.0 / 9.0;
        let top_left = glam::Vec3::new(-1.0, 1.0, 0.0);
        for (rotation, expected) in [
            (Rotation::None, (-1.0, 1.0)),
            (Rotation::Clockwise90, (81.0 / 256.0, 1.0)),
            (Rotation::Clockwise180, (1.0, -1.0)),
            (Rotation::Clockwise270, (-81.0 / 256.0, -1.0)),
        ] {
            let point = transform((1920, 1080), aspect, AspectMode::Fit, rotation)
                .transform_point3(top_left);
            assert!((point.x - expected.0).abs() < 0.0001, "{rotation:?}");
            assert!((point.y - expected.1).abs() < 0.0001, "{rotation:?}");
        }

        let filled = transform(
            (1920, 1080),
            aspect,
            AspectMode::Fill,
            Rotation::Clockwise90,
        )
        .transform_point3(top_left);
        assert!((filled.x - 1.0).abs() < 0.0001);
        assert!((filled.y - 256.0 / 81.0).abs() < 0.0001);

        let stretched = transform(
            (1920, 1080),
            aspect,
            AspectMode::Stretch,
            Rotation::Clockwise90,
        )
        .transform_point3(top_left);
        assert!((stretched.x - 1.0).abs() < 0.0001);
        assert!((stretched.y - 1.0).abs() < 0.0001);
    }
}
