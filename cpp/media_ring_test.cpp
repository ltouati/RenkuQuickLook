/*
 * Copyright 2026, RenkuOS Contributors.
 * SPDX-License-Identifier: MIT
 *
 * Host C++ unit tests for cpp/media_ring.h (PCM conversion, rate resampling,
 * volume scaling, underrun silence, and cover-art track classification).
 */

#include "media_ring.h"

#include <cassert>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <vector>

static void
test_mono_int16_to_stereo_float_and_volume()
{
	renku_ql::AudioRingBuffer ring(1024);
	int16_t src[4] = { 16384, -16384, 32767, -32768 };
	size_t written = ring.write_pcm(src, 4, 1, renku_ql::kPcmInt16);
	assert(written == 4);
	assert(ring.available_frames() == 4);

	float out[8] = {};
	double consumed = ring.read_resampled(out, 4, 1.0f, 0.5f);
	assert(std::fabs(consumed - 4.0) < 1e-6);
	// 16384 / 32768 = 0.5; * 0.5 volume = 0.25 on both L and R channels
	assert(std::fabs(out[0] - 0.25f) < 1e-4f);
	assert(std::fabs(out[1] - 0.25f) < 1e-4f);
	assert(std::fabs(out[2] + 0.25f) < 1e-4f);
	assert(std::fabs(out[3] + 0.25f) < 1e-4f);
	assert(ring.available_frames() == 0);
}

static void
test_rate_resampling_and_underrun_silence()
{
	renku_ql::AudioRingBuffer ring(64);
	std::vector<float> stereo(40, 0.0f); // 20 stereo frames: linear ramp 0..19
	for (size_t i = 0; i < 20; ++i) {
		stereo[i * 2] = static_cast<float>(i);
		stereo[i * 2 + 1] = -static_cast<float>(i);
	}
	assert(ring.write_pcm(stereo.data(), 20, 2, renku_ql::kPcmFloat) == 20);

	// Play at 2.0x speed: 8 output frames should consume ~16 source frames
	float out[20] = {};
	double consumed = ring.read_resampled(out, 8, 2.0f, 1.0f);
	assert(std::fabs(consumed - 16.0) < 1e-5);
	assert(std::fabs(out[0] - 0.0f) < 1e-4f);
	assert(std::fabs(out[2] - 2.0f) < 1e-4f);
	assert(std::fabs(out[4] - 4.0f) < 1e-4f);
	assert(std::fabs(out[5] + 4.0f) < 1e-4f);

	// Request more frames than remain -> trailing underrun must be silent zeros
	float tail[20];
	for (float& v : tail)
		v = 99.0f;
	double rem = ring.read_resampled(tail, 10, 1.0f, 1.0f);
	assert(rem <= 4.0001);
	assert(tail[18] == 0.0f && tail[19] == 0.0f);
}

static void
test_ring_wraparound_and_clear()
{
	renku_ql::AudioRingBuffer ring(8);
	float ones[12];
	for (float& v : ones)
		v = 1.0f;
	assert(ring.write_pcm(ones, 6, 2, renku_ql::kPcmFloat) == 6);
	float tmp[8] = {};
	assert(ring.read_resampled(tmp, 4, 1.0f, 1.0f) == 4.0);
	assert(ring.available_frames() == 2);
	// Write 5 more frames (wraps around capacity 8)
	assert(ring.write_pcm(ones, 5, 2, renku_ql::kPcmFloat) == 5);
	assert(ring.available_frames() == 7);
	ring.clear();
	assert(ring.available_frames() == 0);
}

static void
test_artwork_track_classification()
{
	assert(renku_ql::is_embedded_artwork_track(true, 1, 0) == true);
	assert(renku_ql::is_embedded_artwork_track(true, 1, 180000000) == true);
	// FFmpeg reports MP3 ID3v2 APIC cover art with inherited container duration & >1/0 frames
	assert(renku_ql::is_embedded_artwork_track(true, 0, 182000000) == true);
	assert(renku_ql::is_embedded_artwork_track(true, 300, 182000000) == true);
	assert(renku_ql::is_embedded_artwork_track(false, 1, 0) == true);
	assert(renku_ql::is_embedded_artwork_track(false, 240, 10000000) == false);
}

int
main()
{
	test_mono_int16_to_stereo_float_and_volume();
	test_rate_resampling_and_underrun_silence();
	test_ring_wraparound_and_clear();
	test_artwork_track_classification();
	std::printf("media_ring_test: all 4 tests passed\n");
	return 0;
}
