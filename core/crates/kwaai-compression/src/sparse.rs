//! Sparse gradient compression
//!
//! Implements top-K selection and other sparsification methods
//! for gradient compression.

use crate::{CompressedData, CompressionError, CompressionResult, Compressor};
use candle_core::{Device, Tensor};
use serde::{Deserialize, Serialize};
use tracing::debug;

/// Top-K gradient compressor
///
/// Keeps only the top-K largest gradients by magnitude,
/// dramatically reducing communication overhead.
pub struct TopKCompressor {
    /// Fraction of gradients to keep (0.0 - 1.0)
    k_fraction: f32,
}

impl TopKCompressor {
    /// Create a new top-K compressor
    ///
    /// # Arguments
    /// * `k_fraction` - Fraction of values to keep (0.0 - 1.0)
    pub fn new(k_fraction: f32) -> Self {
        Self {
            k_fraction: k_fraction.clamp(0.0, 1.0),
        }
    }

    /// Get the k fraction
    pub fn k_fraction(&self) -> f32 {
        self.k_fraction
    }

    /// [`Compressor::decompress`] with the element cap passed in, so the
    /// boundary can be tested without allocating a GiB.
    ///
    /// F-010: the header is attacker-controlled once this type crosses a
    /// wire. Every field is checked before `vec![0.0f32; original_size]`, and
    /// an index outside the tensor is an error, not a value quietly dropped.
    pub fn decompress_within(
        &self,
        compressed: &SparseGradient,
        max_elements: usize,
    ) -> CompressionResult<Tensor> {
        debug!(
            "Sparse decompress: {} non-zero values, shape={:?}",
            compressed.indices.len(),
            compressed.shape
        );
        if compressed.original_size > max_elements {
            return Err(CompressionError::InvalidData(format!(
                "original_size {} exceeds the {}-element cap",
                compressed.original_size, max_elements
            )));
        }
        if compressed.indices.len() != compressed.values.len() {
            return Err(CompressionError::InvalidData(format!(
                "indices ({} entries) and values ({} entries) disagree",
                compressed.indices.len(),
                compressed.values.len()
            )));
        }
        let shape_elements = crate::shape_element_count(&compressed.shape)?;
        if compressed.original_size != shape_elements {
            return Err(CompressionError::InvalidData(format!(
                "original_size {} disagrees with shape {:?} ({} elements)",
                compressed.original_size, compressed.shape, shape_elements
            )));
        }
        let mut data = vec![0.0f32; compressed.original_size];

        for (&idx, &val) in compressed.indices.iter().zip(compressed.values.iter()) {
            let idx = idx as usize;
            if idx >= data.len() {
                return Err(CompressionError::InvalidData(format!(
                    "index {} is out of range for the {}-element tensor",
                    idx,
                    data.len()
                )));
            }
            data[idx] = val;
        }

        Tensor::from_vec(data, compressed.shape.as_slice(), &Device::Cpu)
            .map_err(|e| CompressionError::TensorError(e.to_string()))
    }
}

impl Compressor for TopKCompressor {
    type Compressed = SparseGradient;

    fn compress(&self, tensor: &Tensor) -> CompressionResult<SparseGradient> {
        debug!(
            "Sparse compress tensor shape={:?} k_fraction={}",
            tensor.dims(),
            self.k_fraction
        );
        let data = tensor
            .flatten_all()?
            .to_vec1::<f32>()
            .map_err(|e| CompressionError::TensorError(e.to_string()))?;

        let k = ((data.len() as f32 * self.k_fraction) as usize).max(1);

        // Find indices of top-k by magnitude
        let mut indexed: Vec<(usize, f32)> =
            data.iter().enumerate().map(|(i, &v)| (i, v)).collect();
        indexed.sort_by(|a, b| b.1.abs().partial_cmp(&a.1.abs()).unwrap());

        let top_k: Vec<_> = indexed.into_iter().take(k).collect();

        let sg = SparseGradient {
            indices: top_k.iter().map(|(i, _)| *i as u32).collect(),
            values: top_k.iter().map(|(_, v)| *v).collect(),
            original_size: data.len(),
            shape: tensor.dims().to_vec(),
        };
        debug!(
            "Sparse gradient: kept {}/{} values, ratio={:.2}x",
            sg.indices.len(),
            data.len(),
            sg.compression_ratio()
        );
        Ok(sg)
    }

    fn decompress(&self, compressed: &SparseGradient) -> CompressionResult<Tensor> {
        self.decompress_within(compressed, MAX_TENSOR_ELEMENTS)
    }
}

/// Upper bound on `SparseGradient::original_size` accepted by `decompress`
/// (finding F-010): 2^28 elements = 1 GiB of f32.
///
/// The field is attacker-controlled once this type crosses a wire, and an
/// unbounded `vec![0.0f32; original_size]` is an allocation bomb (the
/// header is a handful of bytes; the alloc is `original_size * 4`). 2^28
/// covers every per-layer gradient the distributed-average path produces
/// today; revisit upward only together with the transport that carries it
/// (kwaai-distributed is not wired to one yet — that is what keeps this
/// finding latent rather than live).
pub const MAX_TENSOR_ELEMENTS: usize = 1 << 28;

/// Sparse gradient representation
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SparseGradient {
    /// Indices of non-zero values
    pub indices: Vec<u32>,
    /// Non-zero values
    pub values: Vec<f32>,
    /// Original tensor size
    pub original_size: usize,
    /// Original shape
    pub shape: Vec<usize>,
}

impl CompressedData for SparseGradient {
    fn compression_ratio(&self) -> f32 {
        let original = self.original_size_bytes();
        let compressed = self.size_bytes();
        if compressed > 0 {
            original as f32 / compressed as f32
        } else {
            1.0
        }
    }

    fn size_bytes(&self) -> usize {
        // u32 indices + f32 values
        self.indices.len() * 4 + self.values.len() * 4
    }

    fn original_size_bytes(&self) -> usize {
        self.original_size * 4 // f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_topk_compression() {
        let compressor = TopKCompressor::new(0.1); // Keep top 10%

        // Create a test tensor with mostly small values and a few large ones
        let mut data = vec![0.01f32; 100];
        data[10] = 1.0;
        data[50] = -2.0;
        data[90] = 1.5;

        let tensor = Tensor::from_vec(data.clone(), &[100], &Device::Cpu).unwrap();

        // Compress
        let compressed = compressor.compress(&tensor).unwrap();
        assert!(compressed.indices.len() <= 10);
        assert!(compressed.compression_ratio() >= 5.0);

        // The large values should be preserved
        assert!(compressed.values.iter().any(|&v| v.abs() > 0.5));
    }

    #[test]
    fn test_k_fraction_getter() {
        let c = TopKCompressor::new(0.25);
        assert!((c.k_fraction() - 0.25).abs() < 1e-6);
    }

    #[test]
    fn test_k_fraction_clamped() {
        let lo = TopKCompressor::new(-1.0);
        assert_eq!(lo.k_fraction(), 0.0);
        let hi = TopKCompressor::new(2.0);
        assert_eq!(hi.k_fraction(), 1.0);
    }

    #[test]
    fn test_decompress_roundtrip_preserves_large_values() {
        let compressor = TopKCompressor::new(0.1);
        let mut data = vec![0.0f32; 100];
        data[5] = 3.0;
        data[42] = -2.5;
        data[77] = 1.8;
        let tensor = Tensor::from_vec(data.clone(), &[100], &Device::Cpu).unwrap();
        let compressed = compressor.compress(&tensor).unwrap();
        let recovered: Vec<f32> = compressor
            .decompress(&compressed)
            .unwrap()
            .to_vec1()
            .unwrap();
        // Large values at their original positions must be preserved
        assert!((recovered[5] - 3.0).abs() < 1e-4);
        assert!((recovered[42] - (-2.5)).abs() < 1e-4);
        assert!((recovered[77] - 1.8).abs() < 1e-4);
    }

    #[test]
    fn test_k_fraction_one_keeps_all() {
        let compressor = TopKCompressor::new(1.0);
        let data: Vec<f32> = (0..20).map(|i| i as f32).collect();
        let tensor = Tensor::from_vec(data.clone(), &[20], &Device::Cpu).unwrap();
        let compressed = compressor.compress(&tensor).unwrap();
        assert_eq!(compressed.indices.len(), 20);
        let recovered: Vec<f32> = compressor
            .decompress(&compressed)
            .unwrap()
            .to_vec1()
            .unwrap();
        // Every original value should be recovered exactly
        for (orig, got) in data.iter().zip(recovered.iter()) {
            assert!((orig - got).abs() < 1e-4);
        }
    }

    #[test]
    fn test_shape_and_metadata() {
        let compressor = TopKCompressor::new(0.5);
        let data: Vec<f32> = (0..50).map(|i| i as f32).collect();
        let tensor = Tensor::from_vec(data, &[5, 10], &Device::Cpu).unwrap();
        let compressed = compressor.compress(&tensor).unwrap();
        assert_eq!(compressed.shape, vec![5, 10]);
        assert_eq!(compressed.original_size, 50);
        assert_eq!(
            compressed.original_size_bytes(),
            50 * 4,
            "f32 = 4 bytes each"
        );
    }

    #[test]
    fn test_decompress_restores_shape() {
        let compressor = TopKCompressor::new(0.5);
        let data: Vec<f32> = (0..30).map(|i| i as f32).collect();
        let tensor = Tensor::from_vec(data, &[3, 10], &Device::Cpu).unwrap();
        let compressed = compressor.compress(&tensor).unwrap();
        let decompressed = compressor.decompress(&compressed).unwrap();
        assert_eq!(decompressed.dims(), &[3, 10]);
    }

    // ── F-010: hostile-header rejections ───────────────────────────────────

    /// One row of the hostile-header table for sparse decompress.
    struct SparseCase {
        description: &'static str,
        sg: SparseGradient,
        /// The element cap the row is checked against. Production uses
        /// [`MAX_TENSOR_ELEMENTS`]; the boundary rows pass a small one so the
        /// test does not allocate a GiB.
        cap: usize,
        expect: Result<Option<Vec<f32>>, &'static str>,
    }

    fn sparse_cases() -> Vec<SparseCase> {
        let consistent = SparseGradient {
            indices: vec![1, 3],
            values: vec![2.0, 4.0],
            original_size: 4,
            shape: vec![4],
        };
        vec![
            // Positive: a consistent header reconstructs the tensor.
            SparseCase {
                description: "consistent header",
                sg: consistent,
                cap: 4,
                expect: Ok(Some(vec![0.0, 2.0, 0.0, 4.0])),
            },
            // Negative: the allocation bomb is exactly what these rows deny.
            SparseCase {
                description: "original_size far beyond the cap",
                sg: SparseGradient {
                    indices: vec![],
                    values: vec![],
                    original_size: usize::MAX,
                    shape: vec![usize::MAX],
                },
                cap: 4,
                expect: Err("exceeds"),
            },
            SparseCase {
                description: "one past the cap",
                sg: SparseGradient {
                    indices: vec![],
                    values: vec![],
                    original_size: 5,
                    shape: vec![5],
                },
                cap: 4,
                expect: Err("exceeds"),
            },
            // Boundary: exactly at the cap is legal (inclusive).
            SparseCase {
                description: "exactly at the cap",
                sg: SparseGradient {
                    indices: vec![],
                    values: vec![],
                    original_size: 4,
                    shape: vec![4],
                },
                cap: 4,
                expect: Ok(Some(vec![0.0; 4])),
            },
            // Corner: internal consistency of the header itself.
            SparseCase {
                description: "indices longer than values",
                sg: SparseGradient {
                    indices: vec![0, 1],
                    values: vec![1.0],
                    original_size: 4,
                    shape: vec![4],
                },
                cap: 4,
                expect: Err("indices"),
            },
            SparseCase {
                description: "original_size disagrees with shape",
                sg: SparseGradient {
                    indices: vec![0],
                    values: vec![1.0],
                    original_size: 4,
                    shape: vec![5], // product 5 != original_size 4
                },
                cap: 4,
                expect: Err("shape"),
            },
            SparseCase {
                description: "shape element count overflows",
                sg: SparseGradient {
                    indices: vec![],
                    values: vec![],
                    original_size: 4,
                    shape: vec![usize::MAX, 2],
                },
                cap: 4,
                expect: Err("shape"),
            },
            // Negative: an index the tensor cannot hold is refused, not
            // dropped (a dropped value is a wrong tensor returned as Ok).
            SparseCase {
                description: "index one past the last element",
                sg: SparseGradient {
                    indices: vec![4],
                    values: vec![1.0],
                    original_size: 4,
                    shape: vec![4],
                },
                cap: 4,
                expect: Err("out of range"),
            },
            SparseCase {
                description: "index u32::MAX",
                sg: SparseGradient {
                    indices: vec![u32::MAX],
                    values: vec![1.0],
                    original_size: 4,
                    shape: vec![4],
                },
                cap: 4,
                expect: Err("out of range"),
            },
            // Boundary: the last element is in range.
            SparseCase {
                description: "index at the last element",
                sg: SparseGradient {
                    indices: vec![3],
                    values: vec![7.0],
                    original_size: 4,
                    shape: vec![4],
                },
                cap: 4,
                expect: Ok(Some(vec![0.0, 0.0, 0.0, 7.0])),
            },
        ]
    }

    #[test]
    fn sparse_decompress_hostile_header_table() {
        for case in sparse_cases() {
            let c = TopKCompressor::new(0.5);
            let got = c.decompress_within(&case.sg, case.cap);
            let label = case.description;
            match case.expect {
                Ok(expected) => {
                    let tensor = got.unwrap_or_else(|e| panic!("{label}: {e}"));
                    if let Some(expected) = expected {
                        let data = tensor.to_vec1::<f32>().unwrap();
                        assert_eq!(data, expected, "{label}");
                    }
                }
                Err(fragment) => {
                    let err = got.err().unwrap_or_else(|| panic!("{label}: was allowed"));
                    let msg = err.to_string();
                    assert!(
                        msg.contains(fragment),
                        "{label}: {msg:?} lacks {fragment:?}"
                    );
                }
            }
        }
    }

    /// The trait entry point uses the production cap, whatever the table
    /// passes in.
    #[test]
    fn sparse_decompress_uses_the_production_cap() {
        let over = SparseGradient {
            indices: vec![],
            values: vec![],
            original_size: MAX_TENSOR_ELEMENTS + 1,
            shape: vec![MAX_TENSOR_ELEMENTS + 1],
        };
        let err = TopKCompressor::new(0.5)
            .decompress(&over)
            .expect_err("one past MAX_TENSOR_ELEMENTS must be refused");
        assert!(err.to_string().contains("exceeds"), "{err}");
    }
}
