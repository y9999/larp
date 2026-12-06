//! Samplers as the host describes them, from the console's sampler
//! description (`CreateSamplerX`), which names the hardware's sampler
//! fields. (Immediate samplers in shader code come decoded with the
//! translation.)

use windows::Win32::Graphics::Direct3D12::*;

/// The fields both forms share.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fields {
    /// Point 0, bilinear 1, anisotropic point 2, anisotropic bilinear 3.
    mag: u32,
    min: u32,
    /// None 0, point 1, linear 2.
    mip: u32,
    /// Plain 0, minimum 1, maximum 2.
    mode: u32,
    /// Host address modes.
    address: [u32; 3],
    anisotropy: u32,
    /// Host comparison function.
    compare: u32,
    min_lod: f32,
    max_lod: f32,
    bias: f32,
    border: [f32; 4],
}

impl Fields {
    fn host(&self) -> D3D12_SAMPLER_DESC {
        let linear = |f: u32| u32::from(f == 1 || f == 3);
        let aniso = self.mag >= 2 || self.min >= 2;
        // The console compares when the instruction says so, with the
        // sampler's function; the host needs a comparison sampler for that.
        // A sampler given a real test (less ... greater-or-equal) is one;
        // never, always and none are plain samplers.
        const LESS: u32 = 2;
        const GREATER_EQUAL: u32 = 7;
        let compares = (LESS..=GREATER_EQUAL).contains(&self.compare);
        let reduction = match self.mode {
            1 => 2,
            2 => 3,
            _ => u32::from(compares),
        };
        let filter = if aniso {
            0x55
        } else {
            linear(self.min) << 4 | linear(self.mag) << 2 | u32::from(self.mip == 2)
        };
        D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER((reduction << 7 | filter) as i32),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE(self.address[0] as i32),
            AddressV: D3D12_TEXTURE_ADDRESS_MODE(self.address[1] as i32),
            AddressW: D3D12_TEXTURE_ADDRESS_MODE(self.address[2] as i32),
            MipLODBias: self.bias,
            MaxAnisotropy: if aniso {
                self.anisotropy.clamp(1, 16)
            } else {
                1
            },
            ComparisonFunc: D3D12_COMPARISON_FUNC(self.compare.max(1) as i32),
            BorderColor: self.border,
            MinLOD: self.min_lod,
            // Without a mip filter the console samples mip 0 only.
            MaxLOD: if self.mip == 0 {
                self.min_lod
            } else {
                self.max_lod
            },
        }
    }
}

/// The console's sampler description (27 words): flags, magnification,
/// minification, mip and depth filters, filter mode, three address modes,
/// minimum and maximum LOD, LOD bias, secondary bias, anisotropy, its bias
/// and threshold, comparison, border color, then tuning words.
pub(crate) fn console(words: &[u32; 27]) -> D3D12_SAMPLER_DESC {
    let f = |i: usize| f32::from_bits(words[i]);
    let desc = Fields {
        mag: words[1],
        min: words[2],
        mip: words[3],
        mode: words[5],
        address: [words[6], words[7], words[8]],
        min_lod: f(9),
        max_lod: f(10),
        bias: f(11),
        anisotropy: words[13],
        compare: words[16],
        border: [f(17), f(18), f(19), f(20)],
    }
    .host();
    tuned(desc)
}

/// `LARP_ANISO=<2..16>`: the anisotropy material samplers get at least (off
/// unset). Read once.
fn forced_anisotropy() -> Option<u32> {
    static LEVEL: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        let text = std::env::var("LARP_ANISO").ok()?;
        let level = text.trim().parse::<u32>().ok().filter(|v| (2..=16).contains(v));
        match level {
            Some(n) => tracing::info!(level = n, "samplers: material textures filtered anisotropically (LARP_ANISO)"),
            None => tracing::warn!("samplers: LARP_ANISO={text} is not 2..16, not used"),
        }
        level
    })
}

/// A sampler of the title's heap as the host makes it, with `LARP_ANISO`:
/// a plain (no comparison, no minimum or maximum) trilinear sampler that
/// wraps in U and V, as materials' are, filters anisotropically at that
/// level, and an anisotropic one at least at it. Screen passes clamp, so
/// they keep their own filtering. Without the variable, `desc` as it is.
pub(crate) fn tuned(mut desc: D3D12_SAMPLER_DESC) -> D3D12_SAMPLER_DESC {
    let Some(level) = forced_anisotropy() else {
        return desc;
    };
    let filter = desc.Filter.0 as u32;
    if filter >> 7 != 0 {
        return desc;
    }
    const TRILINEAR: u32 = 0x15;
    const ANISOTROPIC: u32 = 0x55;
    let wraps = desc.AddressU == D3D12_TEXTURE_ADDRESS_MODE_WRAP && desc.AddressV == D3D12_TEXTURE_ADDRESS_MODE_WRAP;
    if filter == ANISOTROPIC {
        desc.MaxAnisotropy = desc.MaxAnisotropy.max(level);
    } else if filter == TRILINEAR && wraps {
        desc.Filter = D3D12_FILTER(ANISOTROPIC as i32);
        desc.MaxAnisotropy = level;
    }
    desc
}

#[cfg(test)]
mod aniso_tests {
    use super::*;

    #[test]
    fn without_the_variable_nothing_changes() {
        // The variable is not set in tests.
        let d = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER(0x15),
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            MaxAnisotropy: 1,
            ..Default::default()
        };
        if std::env::var_os("LARP_ANISO").is_none() {
            assert_eq!(tuned(d).Filter, D3D12_FILTER(0x15));
        }
    }
}
