/*
 * Copyright 2026, RenkuOS Contributors.
 * SPDX-License-Identifier: MIT
 *
 * Pure-C++ interleaved stereo float32 PCM ring buffer, linear speed resampler,
 * volume scaler, and embedded cover-art stream heuristic. Unit-tested on Linux
 * host and shared with cpp/media_player_bridge.cpp on RenkuOS/Haiku.
 */
#ifndef RENKU_QUICKLOOK_MEDIA_RING_H
#define RENKU_QUICKLOOK_MEDIA_RING_H

#include <algorithm>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <vector>

namespace renku_ql {

enum PcmSampleFormat : uint32_t {
	kPcmFloat = 0x24,
	kPcmInt32 = 0x04,
	kPcmInt16 = 0x02,
	kPcmUint8 = 0x11,
	kPcmInt8  = 0x01,
};

inline bool
is_embedded_artwork_track(bool isAudioContainer, int64_t frameCount, int64_t durationUs)
{
	if (isAudioContainer)
		return true;
	if (frameCount > 0 && frameCount <= 1)
		return true;
	return frameCount <= 1 && durationUs <= 0;
}

inline float
decode_pcm_sample(const uint8_t* ptr, uint32_t fmt)
{
	switch (fmt) {
		case kPcmFloat: {
			float v = 0.0f;
			std::memcpy(&v, ptr, sizeof(float));
			return std::isfinite(v) ? v : 0.0f;
		}
		case kPcmInt16: {
			int16_t v = 0;
			std::memcpy(&v, ptr, sizeof(int16_t));
			return static_cast<float>(v) / 32768.0f;
		}
		case kPcmInt32: {
			int32_t v = 0;
			std::memcpy(&v, ptr, sizeof(int32_t));
			return static_cast<float>(static_cast<double>(v) / 2147483648.0);
		}
		case kPcmUint8:
			return (static_cast<float>(*ptr) - 128.0f) / 128.0f;
		case kPcmInt8:
			return static_cast<float>(static_cast<int8_t>(*ptr)) / 128.0f;
		default:
			return 0.0f;
	}
}

inline size_t
pcm_sample_bytes(uint32_t fmt)
{
	switch (fmt) {
		case kPcmFloat:
		case kPcmInt32:
			return 4;
		case kPcmInt16:
			return 2;
		case kPcmUint8:
		case kPcmInt8:
			return 1;
		default:
			return 0;
	}
}

class AudioRingBuffer {
public:
	explicit AudioRingBuffer(size_t capacityFrames)
		:
		fCap(capacityFrames > 0 ? capacityFrames : 1),
		fData(fCap * 2, 0.0f),
		fReadPos(0),
		fWritePos(0),
		fCount(0),
		fFracPos(0.0)
	{
	}

	size_t capacity_frames() const { return fCap; }
	size_t available_frames() const { return fCount; }
	size_t free_frames() const { return fCap - fCount; }

	void clear()
	{
		fReadPos = 0;
		fWritePos = 0;
		fCount = 0;
		fFracPos = 0.0;
	}

	size_t write_pcm(const void* src, size_t frames, uint32_t channels, uint32_t fmt)
	{
		if (src == nullptr || frames == 0 || channels == 0)
			return 0;
		size_t sampleBytes = pcm_sample_bytes(fmt);
		if (sampleBytes == 0)
			return 0;

		size_t toWrite = std::min(frames, free_frames());
		const uint8_t* bytes = static_cast<const uint8_t*>(src);
		size_t frameStride = sampleBytes * static_cast<size_t>(channels);

		for (size_t i = 0; i < toWrite; ++i) {
			const uint8_t* fp = bytes + i * frameStride;
			float left = 0.0f;
			float right = 0.0f;
			if (channels == 1) {
				left = decode_pcm_sample(fp, fmt);
				right = left;
			} else if (channels == 2) {
				left = decode_pcm_sample(fp, fmt);
				right = decode_pcm_sample(fp + sampleBytes, fmt);
			} else {
				// Downmix multi-channel (e.g. 5.1) evenly to stereo.
				float sumL = 0.0f;
				float sumR = 0.0f;
				uint32_t cntL = 0;
				uint32_t cntR = 0;
				for (uint32_t ch = 0; ch < channels; ++ch) {
					float s = decode_pcm_sample(fp + ch * sampleBytes, fmt);
					if ((ch & 1U) == 0) {
						sumL += s;
						cntL++;
					} else {
						sumR += s;
						cntR++;
					}
				}
				left = cntL > 0 ? sumL / static_cast<float>(cntL) : 0.0f;
				right = cntR > 0 ? sumR / static_cast<float>(cntR) : left;
			}
			fData[fWritePos * 2] = left;
			fData[fWritePos * 2 + 1] = right;
			fWritePos = (fWritePos + 1) % fCap;
		}
		fCount += toWrite;
		return toWrite;
	}

	// Reads `outFrames` stereo float32 frames at `rate` speed (0.5..2.0) scaled by `gain`.
	// Returns the fractional number of source frames consumed (for accurate clock advance).
	double read_resampled(float* outStereo, size_t outFrames, float rate, float gain)
	{
		if (outStereo == nullptr || outFrames == 0)
			return 0.0;
		float clampedRate = std::isfinite(rate) ? std::clamp(rate, 0.05f, 8.0f) : 1.0f;
		float clampedGain = std::isfinite(gain) ? std::clamp(gain, 0.0f, 1.0f) : 1.0f;

		double totalConsumed = 0.0;
		for (size_t i = 0; i < outFrames; ++i) {
			if (fCount == 0) {
				outStereo[i * 2] = 0.0f;
				outStereo[i * 2 + 1] = 0.0f;
				continue;
			}
			size_t idx0 = fReadPos;
			size_t idx1 = (fCount > 1) ? ((fReadPos + 1) % fCap) : fReadPos;
			float t = static_cast<float>(fFracPos);
			float l = fData[idx0 * 2] * (1.0f - t) + fData[idx1 * 2] * t;
			float r = fData[idx0 * 2 + 1] * (1.0f - t) + fData[idx1 * 2 + 1] * t;
			outStereo[i * 2] = l * clampedGain;
			outStereo[i * 2 + 1] = r * clampedGain;

			double prevFrac = fFracPos;
			double nextPos = prevFrac + static_cast<double>(clampedRate);
			size_t step = static_cast<size_t>(std::floor(nextPos));
			if (step >= fCount) {
				double actual = static_cast<double>(fCount) - prevFrac;
				totalConsumed += std::max(0.0, actual);
				fReadPos = (fReadPos + fCount) % fCap;
				fCount = 0;
				fFracPos = 0.0;
			} else {
				fReadPos = (fReadPos + step) % fCap;
				fCount -= step;
				fFracPos = nextPos - static_cast<double>(step);
				totalConsumed += static_cast<double>(clampedRate);
			}
		}
		return totalConsumed;
	}

private:
	size_t fCap;
	std::vector<float> fData;
	size_t fReadPos;
	size_t fWritePos;
	size_t fCount;
	double fFracPos;
};

} // namespace renku_ql

#endif // RENKU_QUICKLOOK_MEDIA_RING_H
