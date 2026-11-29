//! Minimal reader for NumPy `.npy` files: 1-D or 2-D, little-endian `f4`/`f8`,
//! C order. Enough to load the embedding caches written by the research
//! prototype, without a dependency.

use std::fs;
use std::path::Path;

use faer::Mat;

#[derive(Debug)]
pub enum NpyError {
    Io(std::io::Error),
    Format(String),
}

impl std::fmt::Display for NpyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NpyError::Io(e) => write!(f, "npy io: {e}"),
            NpyError::Format(s) => write!(f, "npy format: {s}"),
        }
    }
}

impl std::error::Error for NpyError {}

impl From<std::io::Error> for NpyError {
    fn from(e: std::io::Error) -> Self {
        NpyError::Io(e)
    }
}

fn header_value<'a>(header: &'a str, key: &str) -> Result<&'a str, NpyError> {
    let k = format!("'{key}':");
    let start = header
        .find(&k)
        .ok_or_else(|| NpyError::Format(format!("missing {key}")))?
        + k.len();
    Ok(header[start..].trim_start())
}

/// Read a 1-D or 2-D float `.npy` into a matrix (1-D becomes a single row).
pub fn read_matrix(path: &Path) -> Result<Mat<f64>, NpyError> {
    let bytes = fs::read(path)?;
    if bytes.len() < 10 || &bytes[..6] != b"\x93NUMPY" {
        return Err(NpyError::Format(format!(
            "{}: not an .npy file",
            path.display()
        )));
    }
    let major = bytes[6];
    let (hlen, hstart) = if major == 1 {
        (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, 10)
    } else {
        (
            u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize,
            12,
        )
    };
    let header = std::str::from_utf8(&bytes[hstart..hstart + hlen])
        .map_err(|_| NpyError::Format("header not utf-8".into()))?;
    let descr = header_value(header, "descr")?;
    let width = if descr.starts_with("'<f4'") {
        4
    } else if descr.starts_with("'<f8'") {
        8
    } else {
        return Err(NpyError::Format(format!("unsupported dtype {descr}")));
    };
    if header_value(header, "fortran_order")?.starts_with("True") {
        return Err(NpyError::Format("fortran order not supported".into()));
    }
    let shape_str = header_value(header, "shape")?;
    let inner = &shape_str[1..shape_str
        .find(')')
        .ok_or_else(|| NpyError::Format("bad shape".into()))?];
    let dims: Vec<usize> = inner
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse()
                .map_err(|_| NpyError::Format(format!("bad dim {s}")))
        })
        .collect::<Result<_, _>>()?;
    let (rows, cols) = match dims.as_slice() {
        [n] => (1, *n),
        [r, c] => (*r, *c),
        _ => {
            return Err(NpyError::Format(format!(
                "expected 1-D or 2-D, got {dims:?}"
            )))
        }
    };
    let data = &bytes[hstart + hlen..];
    if data.len() < rows * cols * width {
        return Err(NpyError::Format("truncated data".into()));
    }
    let get = |idx: usize| -> f64 {
        let o = idx * width;
        if width == 4 {
            f32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]) as f64
        } else {
            f64::from_le_bytes([
                data[o],
                data[o + 1],
                data[o + 2],
                data[o + 3],
                data[o + 4],
                data[o + 5],
                data[o + 6],
                data[o + 7],
            ])
        }
    };
    Ok(Mat::from_fn(rows, cols, |i, j| get(i * cols + j)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_npy(path: &Path, descr: &str, shape: &str, payload: &[u8]) {
        let mut header =
            format!("{{'descr': '{descr}', 'fortran_order': False, 'shape': {shape}, }}");
        while (10 + header.len() + 1) % 64 != 0 {
            header.push(' ');
        }
        header.push('\n');
        let mut out = b"\x93NUMPY\x01\x00".to_vec();
        out.extend_from_slice(&(header.len() as u16).to_le_bytes());
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(payload);
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn reads_f4_and_f8() {
        let dir = std::env::temp_dir().join(format!("kwaai-attitude-npy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let vals = [1.0f32, -2.5, 3.25, f32::NAN, 0.5, 6.0];
        let p4 = dir.join("a.npy");
        write_npy(
            &p4,
            "<f4",
            "(2, 3)",
            &vals
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>(),
        );
        let m = read_matrix(&p4).unwrap();
        assert_eq!((m.nrows(), m.ncols()), (2, 3));
        assert_eq!(m[(0, 1)], -2.5);
        assert!(m[(1, 0)].is_nan());
        let p8 = dir.join("b.npy");
        write_npy(
            &p8,
            "<f8",
            "(3,)",
            &[1.0f64, 2.0, 3.0]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>(),
        );
        let v = read_matrix(&p8).unwrap();
        assert_eq!((v.nrows(), v.ncols(), v[(0, 2)]), (1, 3, 3.0));
        std::fs::remove_dir_all(&dir).ok();
    }
}
