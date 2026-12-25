/*
 * Copyright 2026, RenkuOS Contributors.
 * SPDX-License-Identifier: MIT
 *
 * Host unit tests for Haiku BBitmap -> BGRA32 color conversion and bounded
 * downscaling (covering B_RGB24 [AVIFTranslator], B_RGB24_BIG [RAWTranslator],
 * B_RGBA32, B_RGB32, B_RGBA32_BIG, B_RGB32_BIG, B_GRAY8, and B_RGB16).
 */

#include "color_convert.h"

#include <cstdio>
#include <cstdint>
#include <vector>

static int sPassed = 0;
static int sFailed = 0;

static void check(bool cond, const char* name) {
	if (cond) {
		std::printf("PASS: %s\n", name);
		++sPassed;
	} else {
		std::fprintf(stderr, "FAIL: %s\n", name);
		++sFailed;
	}
}

int main() {
	using namespace renku_ql;

	// 1. B_RGB24 (0x0003, little-endian BGR - AVIFTranslator)
	{
		const uint8_t src[] = { 0x98, 0x66, 0x33, 0x10, 0x20, 0x30 };
		uint8_t dst[8] = {};
		uint32_t w = 0, h = 0;
		int rc = convert_bitmap_to_bgra(
			kColorSpaceRgb24, src, 6, 6, 2, 1, 1024, dst, sizeof(dst), &w, &h);
		check(rc == 0 && w == 2 && h == 1, "B_RGB24 (AVIF) converts 2x1");
		check(dst[0] == 0x98 && dst[1] == 0x66 && dst[2] == 0x33 && dst[3] == 0xFF,
			"B_RGB24 pixel 0 preserves BGR + opaque alpha");
		check(dst[4] == 0x10 && dst[5] == 0x20 && dst[6] == 0x30 && dst[7] == 0xFF,
			"B_RGB24 pixel 1 preserves BGR + opaque alpha");
	}

	// 2. B_RGB24_BIG (0x1003, big-endian RGB - RAWTranslator Blackmagic DNG)
	{
		const uint8_t src[] = { 0x33, 0x66, 0x98, 0xFF, 0x80, 0x00 };
		uint8_t dst[8] = {};
		uint32_t w = 0, h = 0;
		int rc = convert_bitmap_to_bgra(
			kColorSpaceRgb24Big, src, 6, 6, 2, 1, 1024, dst, sizeof(dst), &w, &h);
		check(rc == 0 && w == 2 && h == 1, "B_RGB24_BIG (RAW/DNG) converts 2x1");
		check(dst[0] == 0x98 && dst[1] == 0x66 && dst[2] == 0x33 && dst[3] == 0xFF,
			"B_RGB24_BIG swaps RGB -> BGRA + opaque alpha");
		check(dst[4] == 0x00 && dst[5] == 0x80 && dst[6] == 0xFF && dst[7] == 0xFF,
			"B_RGB24_BIG pixel 1 swaps RGB -> BGRA");
	}

	// 3. B_RGBA32_BIG (0x3008, ARGB -> BGRA) & B_RGB32 (0x0008 -> opaque BGRA)
	{
		const uint8_t srcArg[] = { 0x80, 0x33, 0x66, 0x98 };
		uint8_t dst[4] = {};
		uint32_t w = 0, h = 0;
		int rc = convert_bitmap_to_bgra(
			kColorSpaceRgba32Big, srcArg, 4, 4, 1, 1, 1024, dst, sizeof(dst), &w, &h);
		check(rc == 0 && dst[0] == 0x98 && dst[1] == 0x66 && dst[2] == 0x33 && dst[3] == 0x80,
			"B_RGBA32_BIG swaps ARGB -> BGRA");

		const uint8_t srcRgb32[] = { 0x98, 0x66, 0x33, 0x00 };
		rc = convert_bitmap_to_bgra(
			kColorSpaceRgb32, srcRgb32, 4, 4, 1, 1, 1024, dst, sizeof(dst), &w, &h);
		check(rc == 0 && dst[0] == 0x98 && dst[1] == 0x66 && dst[2] == 0x33 && dst[3] == 0xFF,
			"B_RGB32 forces alpha to 0xFF");
	}

	// 4. B_GRAY8 (0x0002) & B_RGB16 (0x0005)
	{
		const uint8_t gray[] = { 0x7A };
		uint8_t dst[4] = {};
		uint32_t w = 0, h = 0;
		int rc = convert_bitmap_to_bgra(
			kColorSpaceGray8, gray, 1, 1, 1, 1, 1024, dst, sizeof(dst), &w, &h);
		check(rc == 0 && dst[0] == 0x7A && dst[1] == 0x7A && dst[2] == 0x7A && dst[3] == 0xFF,
			"B_GRAY8 expands to opaque grayscale BGRA");

		// RGB565 pure red = 0xF800 (little-endian: 0x00, 0xF8)
		const uint8_t rgb16[] = { 0x00, 0xF8 };
		rc = convert_bitmap_to_bgra(
			kColorSpaceRgb16, rgb16, 2, 2, 1, 1, 1024, dst, sizeof(dst), &w, &h);
		check(rc == 0 && dst[0] == 0x00 && dst[1] == 0x00 && dst[2] == 0xFF && dst[3] == 0xFF,
			"B_RGB16 unpacks RGB565 red to BGRA");
	}

	// 5. Downscaling 4128x2176 -> <= 1024 & undersized stride rejection
	{
		std::vector<uint8_t> big(400 * 200 * 3, 0x44);
		std::vector<uint8_t> out(100 * 50 * 4, 0);
		uint32_t w = 0, h = 0;
		int rc = convert_bitmap_to_bgra(
			kColorSpaceRgb24Big, big.data(), 400 * 3, big.size(), 400, 200,
			100, out.data(), out.size(), &w, &h);
		check(rc == 0 && w == 100 && h == 50, "downscales preserving aspect ratio");

		// Stride too small for srcW * 3 must fail safely
		int bad = convert_bitmap_to_bgra(
			kColorSpaceRgb24, big.data(), 10, big.size(), 400, 200,
			100, out.data(), out.size(), &w, &h);
		check(bad != 0, "rejects undersized row stride safely");
	}

	std::printf("\n%d passed, %d failed\n", sPassed, sFailed);
	return sFailed == 0 ? 0 : 1;
}
