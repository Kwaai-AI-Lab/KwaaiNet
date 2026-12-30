//! Blockwise 8-bit quantization
//!
//! Implements Hivemind-style blockwise quantization for efficient
//! gradient and tensor compression.

use crate::{CompressedData, CompressionError, CompressionResult, Compressor};
use candle_core::{Device, Tensor};
use half::f16;
use serde::{Deserialize, Serialize};
use tracing::debug;

/// Blockwise 8-bit quantizer
///
/// Quantizes tensors in blocks, with per-block scaling factors.
/// Achieves ~4x compression with minimal accuracy loss.
pub struct BlockwiseQuantizer {
    /// Block size for quantization
    block_size: usize,
}

impl BlockwiseQuantizer {
    /// Create a new quantizer with the given block size
    pub fn new(block_size: usize) -> Self {
        Self { block_size }
    }

    /// Get the block size
    pub fn block_size(&self) -> usize {
        self.block_size
    }
}

impl Compressor for BlockwiseQuantizer {
    type Compressed = QuantizedTensor;

    fn compress(&self, tensor: &Tensor) -> CompressionResult<QuantizedTensor> {
        debug!(
            "Quantizing tensor shape={:?} block_size={}",
            tensor.dims(),
            self.block_size
        );
        if self.block_size == 0 {
            return Err(CompressionError::InvalidData(
                "block_size must be non-zero".to_string(),
            ));
        }

        let data = tensor
            .flatten_all()?
            .to_vec1::<f32>()
            .map_err(|e| CompressionError::TensorError(e.to_string()))?;

        let mut quantized = Vec::with_capacity(data.len());
        let mut scales = Vec::with_capacity(data.len() / self.block_size + 1);

        for block in data.chunks(self.block_size) {
            // Find max absolute value in block
            let max_abs = block.iter().map(|x| x.abs()).fold(0.0f32, f32::max);

            let scale = if max_abs > 0.0 { max_abs / 127.0 } else { 1.0 };
            scales.push(f16::from_f32(scale));

            // Quantize block
            for &val in block {
                let q = if scale > 0.0 {
                    (val / scale).round().clamp(-127.0, 127.0) as i8
                } else {
                    0i8
                };
                quantized.push(q);
            }
        }

        let qt = QuantizedTensor {
            data: quantized,
            scales,
            shape: tensor.dims().to_vec(),
            block_size: self.block_size,
        };
        debug!(
            "Quantized tensor: ratio={:.2}x, {} bytes",
            qt.compression_ratio(),
            qt.size_bytes()
        );
        Ok(qt)
    }

    fn decompress(&self, compressed: &QuantizedTensor) -> CompressionResult<Tensor> {
        debug!("Dequantizing tensor shape={:?}", compressed.shape);
        // F-010: the header is attacker-controlled once this type crosses a
        // wire. chunks(0) panics; a missing scale silently dequantizes with
        // 1.0 — wrong values instead of an error; and a shape whose element
        // count disagrees with the data is accepted by `Tensor::from_vec`
        // (candle 0.10 does not check a plain shape) and panics on the first
        // read. All three are checked before anything is allocated.
        if compressed.block_size == 0 {
            return Err(CompressionError::InvalidData(
                "block_size must be non-zero".to_string(),
            ));
        }
        let expected_scales = compressed.data.len().div_ceil(compressed.block_size);
        if compressed.scales.len() != expected_scales {
            return Err(CompressionError::InvalidData(format!(
                "scales ({} entries) disagree with the {} blocks the data implies",
                compressed.scales.len(),
                expected_scales
            )));
        }
        let shape_elements = crate::shape_element_count(&compressed.shape)?;
        if shape_elements != compressed.data.len() {
            return Err(CompressionError::InvalidData(format!(
                "shape {:?} has {} elements, but the data holds {}",
                compressed.shape,
                shape_elements,
                compressed.data.len()
            )));
        }
        let mut data = Vec::with_capacity(compressed.data.len());

        for (block_idx, block) in compressed.data.chunks(compressed.block_size).enumerate() {
            // In range by the scales-count check above.
            let scale = compressed.scales[block_idx].to_f32();
            for &q in block {
                data.push(q as f32 * scale);
            }
        }

        Tensor::from_vec(data, compressed.shape.as_slice(), &Device::Cpu)
            .map_err(|e| CompressionError::TensorError(e.to_string()))
    }
}

/// Quantized tensor representation
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuantizedTensor {
    /// Quantized values (int8)
    pub data: Vec<i8>,
    /// Per-block scaling factors (f16)
    pub scales: Vec<f16>,
    /// Original tensor shape
    pub shape: Vec<usize>,
    /// Block size used for quantization
    pub block_size: usize,
}

impl CompressedData for QuantizedTensor {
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
        // int8 data + f16 scales
        self.data.len() + self.scales.len() * 2
    }

    fn original_size_bytes(&self) -> usize {
        // f32 original
        self.data.len() * 4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quantization_roundtrip() {
        let quantizer = BlockwiseQuantizer::new(64);

        // Create a test tensor
        let data: Vec<f32> = (0..256).map(|i| i as f32 * 0.1).collect();
        let tensor = Tensor::from_vec(data.clone(), &[256], &Device::Cpu).unwrap();

        // Compress
        let compressed = quantizer.compress(&tensor).unwrap();
        assert!(compressed.compression_ratio() > 3.0);

        // Decompress
        let decompressed = quantizer.decompress(&compressed).unwrap();
        let decompressed_data: Vec<f32> = decompressed.to_vec1().unwrap();

        // Check approximate equality (quantization introduces some error)
        for (orig, decomp) in data.iter().zip(decompressed_data.iter()) {
            assert!((orig - decomp).abs() < 0.5, "Quantization error too large");
        }
    }

    #[test]
    fn test_block_size_getter() {
        let q = BlockwiseQuantizer::new(32);
        assert_eq!(q.block_size(), 32);
        let q2 = BlockwiseQuantizer::new(128);
        assert_eq!(q2.block_size(), 128);
    }

    #[test]
    fn test_shape_preserved_after_roundtrip() {
        let quantizer = BlockwiseQuantizer::new(16);
        let data: Vec<f32> = (0..48).map(|i| i as f32).collect();
        let tensor = Tensor::from_vec(data, &[3, 16], &Device::Cpu).unwrap();
        let compressed = quantizer.compress(&tensor).unwrap();
        assert_eq!(compressed.shape, vec![3, 16]);
        let decompressed = quantizer.decompress(&compressed).unwrap();
        assert_eq!(decompressed.dims(), &[3, 16]);
    }

    #[test]
    fn test_multi_block_tensor() {
        let block_size = 8;
        let quantizer = BlockwiseQuantizer::new(block_size);
        // 40 elements → 5 blocks of 8
        let data: Vec<f32> = (0..40).map(|i| (i as f32 - 20.0) * 0.5).collect();
        let tensor = Tensor::from_vec(data.clone(), &[40], &Device::Cpu).unwrap();
        let compressed = quantizer.compress(&tensor).unwrap();
        // Each block gets one scale entry
        assert_eq!(compressed.scales.len(), 5);
        assert_eq!(compressed.data.len(), 40);
        let recovered: Vec<f32> = quantizer
            .decompress(&compressed)
            .unwrap()
            .to_vec1()
            .unwrap();
        for (orig, got) in data.iter().zip(recovered.iter()) {
            assert!((orig - got).abs() < 0.2, "orig={orig} got={got}");
        }
    }

    #[test]
    fn test_all_zeros_tensor() {
        let quantizer = BlockwiseQuantizer::new(64);
        let data = vec![0.0f32; 64];
        let tensor = Tensor::from_vec(data.clone(), &[64], &Device::Cpu).unwrap();
        let compressed = quantizer.compress(&tensor).unwrap();
        let recovered: Vec<f32> = quantizer
            .decompress(&compressed)
            .unwrap()
            .to_vec1()
            .unwrap();
        for v in recovered {
            assert_eq!(v, 0.0);
        }
    }

    #[test]
    fn test_size_bytes_less_than_original() {
        let quantizer = BlockwiseQuantizer::new(64);
        let data: Vec<f32> = (0..256).map(|i| i as f32).collect();
        let tensor = Tensor::from_vec(data, &[256], &Device::Cpu).unwrap();
        let compressed = quantizer.compress(&tensor).unwrap();
        assert!(compressed.size_bytes() < compressed.original_size_bytes());
    }

    // ── F-010: hostile-header rejections ───────────────────────────────────

    fn host_tensor(data: &[f32]) -> candle_core::Tensor {
        candle_core::Tensor::from_vec(data.to_vec(), data.len(), &candle_core::Device::Cpu).unwrap()
    }

    /// One row of the hostile-header table for quantized decompress.
    struct QuantCase {
        description: &'static str,
        qt: QuantizedTensor,
        expect: Result<Option<Vec<f32>>, &'static str>,
    }

    fn quant_cases() -> Vec<QuantCase> {
        let consistent = QuantizedTensor {
            data: vec![100, -100],
            scales: vec![half::f16::from_f32(1.0)],
            shape: vec![2],
            block_size: 2,
        };
        vec![
            // Positive: a consistent header reconstructs the tensor.
            QuantCase {
                description: "consistent header",
                qt: consistent,
                expect: Ok(Some(vec![100.0, -100.0])),
            },
            // Boundary: block_size equal to the data length is one block.
            QuantCase {
                description: "block_size equals data length",
                qt: QuantizedTensor {
                    data: vec![50],
                    scales: vec![half::f16::from_f32(2.0)],
                    shape: vec![1],
                    block_size: 1,
                },
                expect: Ok(Some(vec![100.0])),
            },
            // Negative: block_size zero is a panic today (chunks(0)) — the
            // finding's second half.
            QuantCase {
                description: "block_size zero",
                qt: QuantizedTensor {
                    data: vec![1, 2, 3],
                    scales: vec![half::f16::from_f32(1.0)],
                    shape: vec![3],
                    block_size: 0,
                },
                expect: Err("block_size"),
            },
            QuantCase {
                description: "block_size zero with empty data",
                qt: QuantizedTensor {
                    data: vec![],
                    scales: vec![],
                    shape: vec![0],
                    block_size: 0,
                },
                expect: Err("block_size"),
            },
            // Corner: a scales count that disagrees with the block count
            // silently defaults every missing scale to 1.0 today — wrong
            // values instead of an error.
            QuantCase {
                description: "scales count disagrees with block count",
                qt: QuantizedTensor {
                    data: vec![100, 100, 100],
                    scales: vec![half::f16::from_f32(2.0)], // one scale, ceil(3/2)=2 blocks
                    shape: vec![3],
                    block_size: 2,
                },
                expect: Err("scales"),
            },
            // Positive: a multi-dimensional shape whose product matches.
            QuantCase {
                description: "two-dimensional shape consistent with the data",
                qt: QuantizedTensor {
                    data: vec![1, 2, 3, 4],
                    scales: vec![half::f16::from_f32(1.0)],
                    shape: vec![2, 2],
                    block_size: 4,
                },
                expect: Ok(Some(vec![1.0, 2.0, 3.0, 4.0])),
            },
            // Negative: candle accepts this shape with two bytes of data and
            // the first read panics — the reviewer's reproduction.
            QuantCase {
                description: "shape claims more elements than the data holds",
                qt: QuantizedTensor {
                    data: vec![1, 2],
                    scales: vec![half::f16::from_f32(1.0)],
                    shape: vec![1_000_000],
                    block_size: 2,
                },
                expect: Err("shape"),
            },
            QuantCase {
                description: "shape claims fewer elements than the data holds",
                qt: QuantizedTensor {
                    data: vec![1, 2, 3, 4],
                    scales: vec![half::f16::from_f32(1.0)],
                    shape: vec![3],
                    block_size: 4,
                },
                expect: Err("shape"),
            },
            QuantCase {
                description: "shape element count overflows",
                qt: QuantizedTensor {
                    data: vec![1, 2],
                    scales: vec![half::f16::from_f32(1.0)],
                    shape: vec![usize::MAX, 2],
                    block_size: 2,
                },
                expect: Err("overflows"),
            },
        ]
    }

    #[test]
    fn quantized_decompress_hostile_header_table() {
        for case in quant_cases() {
            let q = BlockwiseQuantizer::new(2);
            let got = q.decompress(&case.qt);
            let label = case.description;
            match case.expect {
                Ok(expected) => {
                    let tensor = got.unwrap_or_else(|e| panic!("{label}: {e}"));
                    assert_eq!(tensor.dims(), case.qt.shape.as_slice(), "{label}: dims");
                    if let Some(expected) = expected {
                        let data = tensor.flatten_all().unwrap().to_vec1::<f32>().unwrap();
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

    /// Compress with block_size 0 is the same panic from the other side.
    #[test]
    fn quantizer_new_zero_block_size_rejects_in_compress() {
        let q = BlockwiseQuantizer::new(0);
        let got = q.compress(&host_tensor(&[1.0, 2.0, 3.0, 4.0]));
        let err = got
            .err()
            .unwrap_or_else(|| panic!("block_size 0 must be rejected in compress"));
        assert!(
            err.to_string().contains("block_size"),
            "{err} lacks 'block_size'"
        );
    }
}
