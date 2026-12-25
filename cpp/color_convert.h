/*
 * Copyright 2026, RenkuOS Contributors.
 * SPDX-License-Identifier: MIT
 *
 * Pure-C++ bounds-checked Haiku BBitmap -> BGRA32 color conversion and
 * aspect-preserving downscaling helper (unit-testable on Linux host and
 * used directly by quicklook_bridge.cpp on RenkuOS/Haiku).
 */
#ifndef RENKU_QUICKLOOK_COLOR_CONVERT_H
#define RENKU_QUICKLOOK_COLOR_CONVERT_H

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstring>

namespace renku_ql {

// Canonical Haiku color_space enum values from <GraphicsDefs.h>.
static constexpr uint32_t kColorSpaceGray8      = 0x0002;
static constexpr uint32_t kColorSpaceRgb24      = 0x0003; // BGR  8:8:8 (AVIFTranslator)
static constexpr uint32_t kColorSpaceRgb15      = 0x0004; // BGR  5:5:5
static constexpr uint32_t kColorSpaceRgb16      = 0x0005; // BGR  5:6:5
static constexpr uint32_t kColorSpaceRgb32      = 0x0008; // BGRx 8:8:8:8
static constexpr uint32_t kColorSpaceRgb24Big   = 0x1003; // RGB  8:8:8 (RAWTranslator DNG)
static constexpr uint32_t kColorSpaceRgb16Big   = 0x1005; // RGB  5:6:5 big-endian
static constexpr uint32_t kColorSpaceRgb32Big   = 0x1008; // xRGB 8:8:8:8
static constexpr uint32_t kColorSpaceRgba15     = 0x2004; // BGRA 5:5:5:1
static constexpr uint32_t kColorSpaceRgba32     = 0x2008; // BGRA 8:8:8:8
static constexpr uint32_t kColorSpaceRgba32Big  = 0x3008; // ARGB 8:8:8:8

inline uint32_t
bytes_per_pixel(uint32_t colorSpace)
{
	switch (colorSpace) {
		case kColorSpaceRgba32:
		case kColorSpaceRgb32:
		case kColorSpaceRgba32Big:
		case kColorSpaceRgb32Big:
			return 4;
		case kColorSpaceRgb24:
		case kColorSpaceRgb24Big:
			return 3;
		case kColorSpaceRgb16:
		case kColorSpaceRgb16Big:
		case kColorSpaceRgb15:
		case kColorSpaceRgba15:
			return 2;
		case kColorSpaceGray8:
			return 1;
		default:
			return 0;
	}
}

inline void
decode_pixel_bgra(uint32_t colorSpace, const uint8_t* row, uint32_t sx, uint8_t out[4])
{
	switch (colorSpace) {
		case kColorSpaceRgba32: {
			const uint8_t* p = row + static_cast<size_t>(sx) * 4U;
			out[0] = p[0];
			out[1] = p[1];
			out[2] = p[2];
			out[3] = p[3];
			break;
		}
		case kColorSpaceRgb32: {
			const uint8_t* p = row + static_cast<size_t>(sx) * 4U;
			out[0] = p[0];
			out[1] = p[1];
			out[2] = p[2];
			out[3] = 0xFF;
			break;
		}
		case kColorSpaceRgba32Big: {
			const uint8_t* p = row + static_cast<size_t>(sx) * 4U;
			out[0] = p[3];
			out[1] = p[2];
			out[2] = p[1];
			out[3] = p[0];
			break;
		}
		case kColorSpaceRgb32Big: {
			const uint8_t* p = row + static_cast<size_t>(sx) * 4U;
			out[0] = p[3];
			out[1] = p[2];
			out[2] = p[1];
			out[3] = 0xFF;
			break;
		}
		case kColorSpaceRgb24: {
			const uint8_t* p = row + static_cast<size_t>(sx) * 3U;
			out[0] = p[0];
			out[1] = p[1];
			out[2] = p[2];
			out[3] = 0xFF;
			break;
		}
		case kColorSpaceRgb24Big: {
			const uint8_t* p = row + static_cast<size_t>(sx) * 3U;
			out[0] = p[2];
			out[1] = p[1];
			out[2] = p[0];
			out[3] = 0xFF;
			break;
		}
		case kColorSpaceGray8: {
			uint8_t v = row[sx];
			out[0] = v;
			out[1] = v;
			out[2] = v;
			out[3] = 0xFF;
			break;
		}
		case kColorSpaceRgb16:
		case kColorSpaceRgb16Big: {
			const uint8_t* p = row + static_cast<size_t>(sx) * 2U;
			uint16_t v = (colorSpace == kColorSpaceRgb16)
				? static_cast<uint16_t>(p[0] | (static_cast<uint16_t>(p[1]) << 8))
				: static_cast<uint16_t>((static_cast<uint16_t>(p[0]) << 8) | p[1]);
			uint8_t r5 = static_cast<uint8_t>((v >> 11) & 0x1F);
			uint8_t g6 = static_cast<uint8_t>((v >> 5) & 0x3F);
			uint8_t b5 = static_cast<uint8_t>(v & 0x1F);
			out[0] = static_cast<uint8_t>((b5 << 3) | (b5 >> 2));
			out[1] = static_cast<uint8_t>((g6 << 2) | (g6 >> 4));
			out[2] = static_cast<uint8_t>((r5 << 3) | (r5 >> 2));
			out[3] = 0xFF;
			break;
		}
		case kColorSpaceRgb15:
		case kColorSpaceRgba15: {
			const uint8_t* p = row + static_cast<size_t>(sx) * 2U;
			uint16_t v = static_cast<uint16_t>(p[0] | (static_cast<uint16_t>(p[1]) << 8));
			uint8_t r5 = static_cast<uint8_t>((v >> 10) & 0x1F);
			uint8_t g5 = static_cast<uint8_t>((v >> 5) & 0x1F);
			uint8_t b5 = static_cast<uint8_t>(v & 0x1F);
			out[0] = static_cast<uint8_t>((b5 << 3) | (b5 >> 2));
			out[1] = static_cast<uint8_t>((g5 << 3) | (g5 >> 2));
			out[2] = static_cast<uint8_t>((r5 << 3) | (r5 >> 2));
			out[3] = (colorSpace == kColorSpaceRgba15 && (v & 0x8000) == 0) ? 0x00 : 0xFF;
			break;
		}
		default:
			out[0] = 0;
			out[1] = 0;
			out[2] = 0;
			out[3] = 0xFF;
			break;
	}
}

inline int32_t
convert_bitmap_to_bgra(uint32_t colorSpace, const uint8_t* src,
	uint32_t srcStride, size_t srcLen, uint32_t srcW, uint32_t srcH,
	uint32_t maxDim, uint8_t* outBgra, size_t outCap,
	uint32_t* outW, uint32_t* outH)
{
	if (src == nullptr || outBgra == nullptr || outW == nullptr || outH == nullptr
		|| srcW == 0 || srcH == 0 || maxDim == 0) {
		return -1;
	}

	uint32_t bpp = bytes_per_pixel(colorSpace);
	if (bpp == 0)
		return -7;

	uint64_t minRowBytes = static_cast<uint64_t>(srcW) * static_cast<uint64_t>(bpp);
	if (srcStride < minRowBytes
		|| static_cast<uint64_t>(srcLen)
			< static_cast<uint64_t>(srcH) * static_cast<uint64_t>(srcStride)) {
		return -9;
	}

	uint32_t dstW = srcW;
	uint32_t dstH = srcH;
	if (dstW > maxDim || dstH > maxDim) {
		double scale = std::min(
			static_cast<double>(maxDim) / static_cast<double>(srcW),
			static_cast<double>(maxDim) / static_cast<double>(srcH));
		dstW = std::max<uint32_t>(1, static_cast<uint32_t>(srcW * scale));
		dstH = std::max<uint32_t>(1, static_cast<uint32_t>(srcH * scale));
	}

	uint64_t needed = static_cast<uint64_t>(dstW) * static_cast<uint64_t>(dstH) * 4ULL;
	if (needed > static_cast<uint64_t>(outCap))
		return -8;

	for (uint32_t y = 0; y < dstH; ++y) {
		uint32_t sy = (dstH == srcH)
			? y
			: static_cast<uint32_t>((static_cast<uint64_t>(y) * srcH) / dstH);
		const uint8_t* srow = src + static_cast<size_t>(sy) * static_cast<size_t>(srcStride);
		uint8_t* drow = outBgra + static_cast<size_t>(y) * static_cast<size_t>(dstW) * 4U;

		if (dstW == srcW && colorSpace == kColorSpaceRgba32) {
			std::memcpy(drow, srow, static_cast<size_t>(dstW) * 4U);
		} else {
			for (uint32_t x = 0; x < dstW; ++x) {
				uint32_t sx = (dstW == srcW)
					? x
					: static_cast<uint32_t>((static_cast<uint64_t>(x) * srcW) / dstW);
				decode_pixel_bgra(colorSpace, srow, sx, drow + static_cast<size_t>(x) * 4U);
			}
		}
	}

	*outW = dstW;
	*outH = dstH;
	return 0;
}

} // namespace renku_ql

#endif // RENKU_QUICKLOOK_COLOR_CONVERT_H
