use ldraw::color::{Color, ColorReference, CustomizedMaterial, Material};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ParticleParams {
    pub color: [f32; 3],
    pub fraction: f32,
    pub vfraction: f32,
    pub min_size: f32,
    pub max_size: f32,
}

impl ParticleParams {
    fn new(
        value: &ldraw::color::Rgba,
        fraction: f32,
        vfraction: f32,
        size: u32,
        minsize: f32,
        maxsize: f32,
    ) -> Self {
        // `SIZE n` gives a fixed size; `MINSIZE`/`MAXSIZE` a range.
        let (min_size, max_size) = if maxsize > 0.0 {
            (minsize.min(maxsize), maxsize)
        } else {
            (size.max(1) as f32, size.max(1) as f32)
        };
        Self {
            color: [
                value.red() as f32 / 255.0,
                value.green() as f32 / 255.0,
                value.blue() as f32 / 255.0,
            ],
            fraction: fraction.clamp(0.0, 1.0),
            vfraction: vfraction.clamp(0.0, 1.0),
            min_size,
            max_size,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Finish {
    #[default]
    Plastic,
    Chrome,
    Pearlescent,
    Rubber,
    MatteMetallic,
    Metal,
    Glitter(ParticleParams),
    Speckle(ParticleParams),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShaderPath {
    #[default]
    Standard,
    Particles,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShadingMaterial {
    pub finish: Finish,
    pub luminance: u8,
}

/// Per-instance material data as laid out in the instance buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuMaterial {
    pub id: u32,
    /// R, G, B, vfraction
    pub color: [f32; 4],
    /// fraction, min radius, max radius, padding
    pub params: [f32; 4],
}

impl Finish {
    pub fn id(&self) -> u32 {
        match self {
            Self::Plastic => 0,
            Self::Chrome => 1,
            Self::Pearlescent => 2,
            Self::Rubber => 3,
            Self::MatteMetallic => 4,
            Self::Metal => 5,
            Self::Glitter(_) => 6,
            Self::Speckle(_) => 7,
        }
    }

    pub fn shader_path(&self) -> ShaderPath {
        match self {
            Self::Glitter(_) | Self::Speckle(_) => ShaderPath::Particles,
            _ => ShaderPath::Standard,
        }
    }

    pub fn particles(&self) -> Option<&ParticleParams> {
        match self {
            Self::Glitter(p) | Self::Speckle(p) => Some(p),
            _ => None,
        }
    }
}

impl From<Finish> for ShadingMaterial {
    fn from(finish: Finish) -> Self {
        Self {
            finish,
            luminance: 0,
        }
    }
}

impl ShadingMaterial {
    pub fn id(&self) -> u32 {
        self.finish.id() | (self.luminance as u32) << 8
    }

    pub fn shader_path(&self) -> ShaderPath {
        self.finish.shader_path()
    }

    pub fn particles(&self) -> Option<&ParticleParams> {
        self.finish.particles()
    }

    pub fn is_luminant(&self) -> bool {
        self.luminance > 0
    }

    pub fn of(color: &Color) -> Self {
        Self {
            finish: Finish::from(&color.material),
            luminance: color.luminance,
        }
    }

    pub fn of_reference(color: &ColorReference) -> Self {
        match color {
            ColorReference::Color(c) => Self::of(c),
            _ => Self::default(),
        }
    }

    pub(crate) fn to_gpu(self) -> GpuMaterial {
        let (color, params) = match self.particles() {
            Some(p) => (
                [p.color[0], p.color[1], p.color[2], p.vfraction],
                [p.fraction, p.min_size * 0.5, p.max_size * 0.5, 0.0],
            ),
            None => ([0.0; 4], [0.0; 4]),
        };
        GpuMaterial {
            id: self.id(),
            color,
            params,
        }
    }

    pub(crate) fn from_gpu(gpu: &GpuMaterial) -> Self {
        let particles = || ParticleParams {
            color: [gpu.color[0], gpu.color[1], gpu.color[2]],
            fraction: gpu.params[0],
            vfraction: gpu.color[3],
            min_size: gpu.params[1] * 2.0,
            max_size: gpu.params[2] * 2.0,
        };
        let finish = match gpu.id & 0xff {
            1 => Finish::Chrome,
            2 => Finish::Pearlescent,
            3 => Finish::Rubber,
            4 => Finish::MatteMetallic,
            5 => Finish::Metal,
            6 => Finish::Glitter(particles()),
            7 => Finish::Speckle(particles()),
            _ => Finish::Plastic,
        };
        Self {
            finish,
            luminance: (gpu.id >> 8) as u8,
        }
    }
}

impl From<&Material> for Finish {
    fn from(material: &Material) -> Self {
        match material {
            Material::Plastic | Material::Custom(CustomizedMaterial::Fabric(_)) => Self::Plastic,
            Material::Chrome => Self::Chrome,
            Material::Pearlescent => Self::Pearlescent,
            Material::Rubber => Self::Rubber,
            Material::MatteMetallic => Self::MatteMetallic,
            Material::Metal => Self::Metal,
            Material::Custom(CustomizedMaterial::Glitter(g)) => Self::Glitter(ParticleParams::new(
                &g.value,
                g.fraction,
                g.vfraction,
                g.size,
                g.minsize,
                g.maxsize,
            )),
            Material::Custom(CustomizedMaterial::Speckle(s)) => Self::Speckle(ParticleParams::new(
                &s.value, s.fraction, 0.0, s.size, s.minsize, s.maxsize,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use ldraw::color::{MaterialGlitter, MaterialSpeckle, Rgba};

    use super::*;

    #[test]
    fn glitter_and_speckle_parameters() {
        let glitter = Finish::from(&Material::Custom(CustomizedMaterial::Glitter(
            MaterialGlitter {
                value: Rgba::new(255, 0, 0, 255),
                luminance: 0,
                fraction: 0.17,
                vfraction: 0.2,
                size: 1,
                minsize: 0.0,
                maxsize: 0.0,
            },
        )));
        let p = glitter.particles().unwrap();
        assert_eq!((p.min_size, p.max_size), (1.0, 1.0));
        assert_eq!(p.color, [1.0, 0.0, 0.0]);
        assert_eq!(glitter.shader_path(), ShaderPath::Particles);

        let speckle = Finish::from(&Material::Custom(CustomizedMaterial::Speckle(
            MaterialSpeckle {
                value: Rgba::new(0, 0, 0, 255),
                luminance: 0,
                fraction: 0.4,
                size: 0,
                minsize: 1.0,
                maxsize: 3.0,
            },
        )));
        let p = speckle.particles().unwrap();
        assert_eq!((p.min_size, p.max_size, p.vfraction), (1.0, 3.0, 0.0));

        assert_eq!(Finish::Chrome.shader_path(), ShaderPath::Standard);
    }

    #[test]
    fn gpu_round_trip() {
        let speckle = Finish::Speckle(ParticleParams {
            color: [0.5, 0.25, 0.125],
            fraction: 0.4,
            vfraction: 0.0,
            min_size: 1.0,
            max_size: 3.0,
        });
        let opal = ShadingMaterial {
            finish: speckle,
            luminance: 5,
        };
        let glow = ShadingMaterial {
            finish: Finish::Plastic,
            luminance: 255,
        };
        for m in [
            Finish::Plastic.into(),
            Finish::Metal.into(),
            speckle.into(),
            opal,
            glow,
        ] {
            assert_eq!(ShadingMaterial::from_gpu(&m.to_gpu()), m);
        }
        assert_eq!(glow.id(), 0xff00);
    }

    #[test]
    fn luminance_comes_from_the_color() {
        let color = Color {
            luminance: 15,
            material: Material::Metal,
            ..Default::default()
        };
        let m = ShadingMaterial::of(&color);
        assert_eq!((m.finish, m.luminance), (Finish::Metal, 15));
        assert!(m.is_luminant());
        assert!(!ShadingMaterial::of_reference(&ColorReference::Current).is_luminant());
    }
}
