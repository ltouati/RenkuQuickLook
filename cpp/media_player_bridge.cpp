/*
 * Copyright 2026, RenkuOS Contributors.
 * SPDX-License-Identifier: MIT
 *
 * Native RenkuOS / Haiku Media Kit audio & video playback bridge for
 * RenkuQuickLook using BMediaFile, BMediaTrack, and BSoundPlayer.
 *
 * Lock hierarchy (strict, deadlock-free):
 *   fCtrlMutex -> fAudioMutex or fFrameMutex (never reversed).
 *   BSoundPlayer's real-time PlayBuffer callback only touches atomics and
 *   fAudioMutex (bounded non-blocking memcpy/resampling, zero disk I/O).
 */

#include "color_convert.h"
#include "media_ring.h"

#include <Entry.h>
#include <MediaDefs.h>
#include <MediaFile.h>
#include <MediaFormats.h>
#include <MediaTrack.h>
#include <Message.h>
#include <OS.h>
#include <SoundPlayer.h>

#include <algorithm>
#include <atomic>
#include <cmath>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <new>
#include <string>
#include <thread>
#include <vector>

extern "C" {

struct RenkuMediaInfo {
	int32_t has_video;
	int32_t has_audio;
	int64_t duration_us;
	uint32_t video_width;
	uint32_t video_height;
	float video_fps;
	uint32_t audio_sample_rate;
	uint32_t audio_channels;
	char codec_summary[128];
	char title[256];
	char artist[256];
};

struct RenkuMediaState {
	int64_t position_us;
	int64_t duration_us;
	int32_t playing;
	int32_t finished;
	float volume;
	float rate;
	uint64_t frame_generation;
	uint32_t frame_width;
	uint32_t frame_height;
};

} // extern "C"

namespace {

static constexpr uint32_t kMaxCoverArtDim = 512;
static constexpr uint32_t kMaxVideoEdge = 1024;
static constexpr uint32_t kMaxDecodedVideoDim = 8192;
static constexpr uint64_t kMaxRawVideoFrameBytes = 64ULL * 1024ULL * 1024ULL;
static constexpr uint32_t kMaxAudioChannels = 16;
static constexpr size_t kMaxRawAudioBufBytes = 4U * 1024U * 1024U;
static constexpr size_t kDefaultRingSeconds = 2;

static bool
path_has_audio_extension(const char* path)
{
	if (path == nullptr)
		return false;
	const char* dot = std::strrchr(path, '.');
	if (dot == nullptr)
		return false;
	std::string ext(dot + 1);
	for (char& c : ext) {
		if (c >= 'A' && c <= 'Z')
			c = static_cast<char>(c - 'A' + 'a');
	}
	return ext == "mp3" || ext == "wav" || ext == "flac" || ext == "ogg"
		|| ext == "opus" || ext == "m4a" || ext == "aac" || ext == "aiff";
}

static bool
find_meta_string(const BMessage& msg, const char* keyLower, const char* keyUpper,
	char* out, size_t outCap)
{
	const char* val = nullptr;
	if ((msg.FindString(keyLower, &val) == B_OK
		|| msg.FindString(keyUpper, &val) == B_OK)
		&& val != nullptr && val[0] != '\0') {
		strlcpy(out, val, outCap);
		return true;
	}
	return false;
}

class RenkuMediaSession;

static std::mutex sActiveSessionsMutex;
static std::vector<RenkuMediaSession*> sActiveSessions;

static void
register_active_session(RenkuMediaSession* s)
{
	std::lock_guard<std::mutex> lock(sActiveSessionsMutex);
	sActiveSessions.push_back(s);
}

static void
unregister_active_session(RenkuMediaSession* s)
{
	std::lock_guard<std::mutex> lock(sActiveSessionsMutex);
	sActiveSessions.erase(
		std::remove(sActiveSessions.begin(), sActiveSessions.end(), s),
		sActiveSessions.end());
}

class RenkuMediaSession {
public:
	RenkuMediaSession()
		:
		fFile(nullptr),
		fVideoTrack(nullptr),
		fAudioTrack(nullptr),
		fSoundPlayer(nullptr),
		fMaxVideoDim(kMaxVideoEdge),
		fVideoWidth(0),
		fVideoHeight(0),
		fVideoStride(0),
		fVideoColorSpace(B_RGB32),
		fVideoFps(24.0f),
		fVideoFrameCount(0),
		fAudioSampleRate(44100),
		fAudioChannels(2),
		fAudioFormat(media_raw_audio_format::B_AUDIO_FLOAT),
		fAudioBufSize(16384),
		fAudioFrameBytes(8),
		fDurationUs(0),
		fAudioRing(44100 * kDefaultRingSeconds),
		fPlaying(false),
		fFinished(false),
		fVolume(1.0f),
		fRate(1.0f),
		fClockUs(0),
		fAudioEof(false),
		fVideoEof(false),
		fQuit(false),
		fSeekPending(false),
		fSeekTargetUs(0),
		fLatestW(0),
		fLatestH(0),
		fFrameGen(0),
		fArtworkW(0),
		fArtworkH(0),
		fHasQueuedVideo(false),
		fQueuedVideoPtsUs(0),
		fLastWallUs(0)
	{
		std::memset(&fInfo, 0, sizeof(fInfo));
	}

	~RenkuMediaSession()
	{
		Close();
	}

	bool Open(const char* path, uint32_t maxVideoDim, RenkuMediaInfo* outInfo)
	{
		if (path == nullptr || path[0] == '\0')
			return false;
		fMaxVideoDim = std::clamp(maxVideoDim, 64U, kMaxVideoEdge);

		entry_ref ref;
		if (get_ref_for_path(path, &ref) != B_OK)
			return false;

		fFile = new (std::nothrow) BMediaFile(&ref);
		if (fFile == nullptr || fFile->InitCheck() != B_OK) {
			Close();
			return false;
		}

		bool isAudioExt = path_has_audio_extension(path);
		int32 trackCount = fFile->CountTracks();
		std::string videoCodec;
		std::string audioCodec;
		BMediaTrack* artworkCandidate = nullptr;

		for (int32 i = 0; i < trackCount; ++i) {
			BMediaTrack* track = fFile->TrackAt(i);
			if (track == nullptr)
				continue;
			media_format fmt;
			fmt.Clear();
			if (track->EncodedFormat(&fmt) != B_OK) {
				fFile->ReleaseTrack(track);
				continue;
			}
			if ((fmt.type == B_MEDIA_ENCODED_VIDEO || fmt.type == B_MEDIA_RAW_VIDEO)
				&& fVideoTrack == nullptr) {
				int64 frames = track->CountFrames();
				bigtime_t dur = track->Duration();
				if (renku_ql::is_embedded_artwork_track(isAudioExt, frames, dur)) {
					if (artworkCandidate == nullptr) {
						artworkCandidate = track;
					} else {
						fFile->ReleaseTrack(track);
					}
					continue;
				}
				if (ConfigureVideoTrack(track, fmt, videoCodec)) {
					fVideoTrack = track;
					continue;
				}
			} else if ((fmt.type == B_MEDIA_ENCODED_AUDIO || fmt.type == B_MEDIA_RAW_AUDIO)
				&& fAudioTrack == nullptr) {
				if (ConfigureAudioTrack(track, fmt, audioCodec)) {
					fAudioTrack = track;
					continue;
				}
			}
			fFile->ReleaseTrack(track);
		}

		if (artworkCandidate != nullptr) {
			if (fAudioTrack != nullptr) {
				DecodeArtworkTrack(artworkCandidate);
			}
			fFile->ReleaseTrack(artworkCandidate);
			artworkCandidate = nullptr;
		}

		if (fVideoTrack == nullptr && fAudioTrack == nullptr) {
			Close();
			return false;
		}

		bigtime_t vDur = fVideoTrack != nullptr ? std::max<bigtime_t>(0, fVideoTrack->Duration()) : 0;
		bigtime_t aDur = fAudioTrack != nullptr ? std::max<bigtime_t>(0, fAudioTrack->Duration()) : 0;
		fDurationUs = std::max(vDur, aDur);
		if (fDurationUs == 0 && fVideoTrack != nullptr && fVideoFrameCount > 0 && fVideoFps > 0.1f) {
			fDurationUs = static_cast<int64_t>(
				(static_cast<double>(fVideoFrameCount) / static_cast<double>(fVideoFps))
				* 1000000.0);
		}

		fInfo.has_video = fVideoTrack != nullptr ? 1 : 0;
		fInfo.has_audio = fAudioTrack != nullptr ? 1 : 0;
		fInfo.duration_us = fDurationUs;
		fInfo.video_width = fVideoWidth;
		fInfo.video_height = fVideoHeight;
		fInfo.video_fps = fVideoFps;
		fInfo.audio_sample_rate = fAudioSampleRate;
		fInfo.audio_channels = fAudioChannels;

		std::string summary;
		if (!videoCodec.empty())
			summary = videoCodec;
		if (!audioCodec.empty()) {
			if (!summary.empty())
				summary += " · ";
			summary += audioCodec;
		}
		if (summary.empty())
			summary = (fVideoTrack != nullptr) ? "Video" : "Audio";
		strlcpy(fInfo.codec_summary, summary.c_str(), sizeof(fInfo.codec_summary));

		BMessage meta;
		if (fFile->GetMetaData(&meta) == B_OK) {
			find_meta_string(meta, "title", "TITLE", fInfo.title, sizeof(fInfo.title));
			find_meta_string(meta, "artist", "ARTIST", fInfo.artist, sizeof(fInfo.artist));
		}

		// Decode initial video frame synchronously so frame 0 renders immediately.
		if (fVideoTrack != nullptr) {
			DecodeAndPublishVideoFrame(true, nullptr);
		}

		// Pre-fill audio ring and open BSoundPlayer (gracefully optional if headless).
		if (fAudioTrack != nullptr) {
			fAudioRing = renku_ql::AudioRingBuffer(
				static_cast<size_t>(std::max<uint32_t>(fAudioSampleRate, 8000))
				* kDefaultRingSeconds);
			PrefillAudioRing();
			InitSoundPlayer();
		}

		register_active_session(this);

		// Start background decode / pacing thread (initially paused; Rust starts playback).
		fLastWallUs = system_time();
		fThread = std::thread(&RenkuMediaSession::DecodeLoop, this);

		if (outInfo != nullptr)
			*outInfo = fInfo;
		return true;
	}

	// Synchronously stops and deletes BSoundPlayer before BMediaRoster/BTimeSource
	// can be torn down by BApplication quitting. Safe to call multiple times.
	void ShutdownSoundPlayerOnly()
	{
		fPlaying.store(false, std::memory_order_release);
		std::lock_guard<std::mutex> plock(fPlayerMutex);
		if (fSoundPlayer != nullptr) {
			fSoundPlayer->SetHasData(false);
			fSoundPlayer->Stop(true, true);
			delete fSoundPlayer;
			fSoundPlayer = nullptr;
		}
		fSoundPlayerActive.store(false, std::memory_order_release);
	}

	void Close()
	{
		unregister_active_session(this);

		{
			std::lock_guard<std::mutex> lock(fCtrlMutex);
			fQuit = true;
			fPlaying.store(false, std::memory_order_release);
		}
		fCtrlCv.notify_all();

		ShutdownSoundPlayerOnly();

		if (fThread.joinable())
			fThread.join();

		if (fFile != nullptr) {
			fFile->ReleaseAllTracks();
			delete fFile;
			fFile = nullptr;
		}
		fVideoTrack = nullptr;
		fAudioTrack = nullptr;
	}

	void SetPlaying(bool playing)
	{
		if (playing && fFinished.load(std::memory_order_acquire)) {
			Seek(0);
		}
		{
			std::lock_guard<std::mutex> lock(fCtrlMutex);
			fPlaying.store(playing, std::memory_order_release);
			if (playing) {
				fFinished.store(false, std::memory_order_release);
				fLastWallUs = system_time();
			}
		}
		{
			std::lock_guard<std::mutex> plock(fPlayerMutex);
			if (fSoundPlayer != nullptr)
				fSoundPlayer->SetHasData(playing);
		}
		fCtrlCv.notify_all();
	}

	void Seek(int64_t targetUs)
	{
		int64_t clamped = std::clamp<int64_t>(targetUs, 0, std::max<int64_t>(0, fDurationUs));
		{
			std::lock_guard<std::mutex> lock(fCtrlMutex);
			fSeekTargetUs = clamped;
			fSeekPending = true;
			fFinished.store(false, std::memory_order_release);
			fClockUs.store(clamped, std::memory_order_release);
			fLastWallUs = system_time();
		}
		{
			std::lock_guard<std::mutex> alock(fAudioMutex);
			fAudioRing.clear();
		}
		fCtrlCv.notify_all();
	}

	void SetVolume(float volume)
	{
		float clamped = std::isfinite(volume) ? std::clamp(volume, 0.0f, 1.0f) : 1.0f;
		fVolume.store(clamped, std::memory_order_release);
	}

	void SetRate(float rate)
	{
		float clamped = std::isfinite(rate) ? std::clamp(rate, 0.5f, 2.0f) : 1.0f;
		fRate.store(clamped, std::memory_order_release);
		fCtrlCv.notify_all();
	}

	void PollState(RenkuMediaState* outState)
	{
		if (outState == nullptr)
			return;
		outState->position_us = fClockUs.load(std::memory_order_acquire);
		outState->duration_us = fDurationUs;
		outState->playing = fPlaying.load(std::memory_order_acquire) ? 1 : 0;
		outState->finished = fFinished.load(std::memory_order_acquire) ? 1 : 0;
		outState->volume = fVolume.load(std::memory_order_acquire);
		outState->rate = fRate.load(std::memory_order_acquire);
		std::lock_guard<std::mutex> flock(fFrameMutex);
		outState->frame_generation = fFrameGen;
		outState->frame_width = fLatestW;
		outState->frame_height = fLatestH;
	}

	int32_t CopyFrame(uint64_t lastGen, uint8_t* outBgra, uint32_t outCap,
		uint32_t* outW, uint32_t* outH, uint64_t* outGen)
	{
		if (outBgra == nullptr || outW == nullptr || outH == nullptr || outGen == nullptr)
			return -1;
		std::lock_guard<std::mutex> flock(fFrameMutex);
		if (fFrameGen == 0 || fFrameGen == lastGen || fLatestFrame.empty())
			return 0;
		if (fLatestFrame.size() > static_cast<size_t>(outCap))
			return -2;
		std::memcpy(outBgra, fLatestFrame.data(), fLatestFrame.size());
		*outW = fLatestW;
		*outH = fLatestH;
		*outGen = fFrameGen;
		return 1;
	}

	int32_t CopyArtwork(uint8_t* outBgra, uint32_t outCap, uint32_t* outW, uint32_t* outH)
	{
		if (outBgra == nullptr || outW == nullptr || outH == nullptr)
			return -1;
		if (fArtworkBgra.empty() || fArtworkW == 0 || fArtworkH == 0)
			return 0;
		if (fArtworkBgra.size() > static_cast<size_t>(outCap))
			return -2;
		std::memcpy(outBgra, fArtworkBgra.data(), fArtworkBgra.size());
		*outW = fArtworkW;
		*outH = fArtworkH;
		return 1;
	}

private:
	bool ConfigureVideoTrack(BMediaTrack* track, const media_format& encFmt,
		std::string& outCodec)
	{
		uint32_t w = encFmt.u.encoded_video.output.display.line_width;
		uint32_t h = encFmt.u.encoded_video.output.display.line_count;
		if (encFmt.type == B_MEDIA_RAW_VIDEO) {
			w = encFmt.u.raw_video.display.line_width;
			h = encFmt.u.raw_video.display.line_count;
		}
		if (w == 0 || h == 0 || w > 8192 || h > 8192)
			return false;

		media_format decFmt;
		decFmt.Clear();
		decFmt.type = B_MEDIA_RAW_VIDEO;
		decFmt.u.raw_video.display.format = B_RGB32;
		decFmt.u.raw_video.display.line_width = w;
		decFmt.u.raw_video.display.line_count = h;
		decFmt.u.raw_video.display.bytes_per_row = w * 4;
		if (track->DecodedFormat(&decFmt) != B_OK || decFmt.type != B_MEDIA_RAW_VIDEO)
			return false;

		fVideoWidth = decFmt.u.raw_video.display.line_width;
		fVideoHeight = decFmt.u.raw_video.display.line_count;
		fVideoColorSpace = decFmt.u.raw_video.display.format;
		uint32_t bpp = renku_ql::bytes_per_pixel(static_cast<uint32_t>(fVideoColorSpace));
		if (bpp == 0 || fVideoWidth == 0 || fVideoHeight == 0
			|| fVideoWidth > kMaxDecodedVideoDim || fVideoHeight > kMaxDecodedVideoDim) {
			return false;
		}
		uint64_t minStride = static_cast<uint64_t>(fVideoWidth) * static_cast<uint64_t>(bpp);
		uint64_t reportedStride = static_cast<uint64_t>(decFmt.u.raw_video.display.bytes_per_row);
		if (reportedStride > minStride + 4096ULL)
			return false;
		uint64_t effectiveStride = std::max<uint64_t>(reportedStride, minStride);
		uint64_t rawSize = effectiveStride * static_cast<uint64_t>(fVideoHeight);
		if (rawSize == 0 || rawSize > kMaxRawVideoFrameBytes)
			return false;
		fVideoStride = static_cast<uint32_t>(effectiveStride);
		float fps = decFmt.u.raw_video.field_rate;
		if (!std::isfinite(fps) || fps <= 0.1f || fps > 240.0f)
			fps = 24.0f;
		fVideoFps = fps;
		fVideoFrameCount = track->CountFrames();

		fRawVideoBuf.assign(static_cast<size_t>(rawSize), 0);
		fStagingBgra.assign(
			static_cast<size_t>(fMaxVideoDim) * static_cast<size_t>(fMaxVideoDim) * 4U, 0);

		media_codec_info cinfo = {};
		if (track->GetCodecInfo(&cinfo) == B_OK && cinfo.short_name[0] != '\0')
			outCodec = cinfo.short_name;
		return true;
	}

	bool ConfigureAudioTrack(BMediaTrack* track, const media_format& /*encFmt*/,
		std::string& outCodec)
	{
		media_format decFmt;
		decFmt.Clear();
		decFmt.type = B_MEDIA_RAW_AUDIO;
		decFmt.u.raw_audio.format = media_raw_audio_format::B_AUDIO_FLOAT;
		decFmt.u.raw_audio.byte_order = B_MEDIA_HOST_ENDIAN;
		decFmt.u.raw_audio.buffer_size = 16384;

		if (track->DecodedFormat(&decFmt) != B_OK || decFmt.type != B_MEDIA_RAW_AUDIO) {
			// Retry with wildcard format so codec chooses its preferred raw PCM format.
			decFmt.Clear();
			decFmt.type = B_MEDIA_RAW_AUDIO;
			if (track->DecodedFormat(&decFmt) != B_OK || decFmt.type != B_MEDIA_RAW_AUDIO)
				return false;
		}

		size_t sampleBytes = renku_ql::pcm_sample_bytes(decFmt.u.raw_audio.format);
		if (sampleBytes == 0 || decFmt.u.raw_audio.channel_count == 0
			|| decFmt.u.raw_audio.channel_count > kMaxAudioChannels) {
			return false;
		}
		if (decFmt.u.raw_audio.buffer_size > kMaxRawAudioBufBytes)
			return false;

		fAudioFormat = decFmt.u.raw_audio.format;
		fAudioChannels = decFmt.u.raw_audio.channel_count;
		float rate = decFmt.u.raw_audio.frame_rate;
		fAudioSampleRate = (std::isfinite(rate) && rate >= 4000.0f && rate <= 384000.0f)
			? static_cast<uint32_t>(rate + 0.5f)
			: 44100U;
		fAudioFrameBytes = sampleBytes * static_cast<size_t>(fAudioChannels);
		size_t desiredBuf = std::max<size_t>(
			decFmt.u.raw_audio.buffer_size, fAudioFrameBytes * 1024);
		fAudioBufSize = std::min<size_t>(desiredBuf, kMaxRawAudioBufBytes);
		if (fAudioBufSize < fAudioFrameBytes)
			return false;
		fRawAudioBuf.assign(fAudioBufSize, 0);

		media_codec_info cinfo = {};
		if (track->GetCodecInfo(&cinfo) == B_OK && cinfo.short_name[0] != '\0')
			outCodec = cinfo.short_name;
		return true;
	}

	void DecodeArtworkTrack(BMediaTrack* track)
	{
		media_format encFmt;
		encFmt.Clear();
		if (track->EncodedFormat(&encFmt) != B_OK)
			return;
		uint32_t w = encFmt.u.encoded_video.output.display.line_width;
		uint32_t h = encFmt.u.encoded_video.output.display.line_count;
		if (w == 0 || h == 0 || w > 4096 || h > 4096)
			return;

		media_format decFmt;
		decFmt.Clear();
		decFmt.type = B_MEDIA_RAW_VIDEO;
		decFmt.u.raw_video.display.format = B_RGB32;
		decFmt.u.raw_video.display.line_width = w;
		decFmt.u.raw_video.display.line_count = h;
		decFmt.u.raw_video.display.bytes_per_row = w * 4;
		if (track->DecodedFormat(&decFmt) != B_OK || decFmt.type != B_MEDIA_RAW_VIDEO)
			return;

		uint32_t dw = decFmt.u.raw_video.display.line_width;
		uint32_t dh = decFmt.u.raw_video.display.line_count;
		uint32_t cs = static_cast<uint32_t>(decFmt.u.raw_video.display.format);
		uint32_t bpp = renku_ql::bytes_per_pixel(cs);
		if (bpp == 0 || dw == 0 || dh == 0 || dw > 4096 || dh > 4096)
			return;
		uint64_t minStride = static_cast<uint64_t>(dw) * static_cast<uint64_t>(bpp);
		uint64_t repStride = static_cast<uint64_t>(decFmt.u.raw_video.display.bytes_per_row);
		if (repStride > minStride + 4096ULL)
			return;
		uint64_t effectiveStride = std::max<uint64_t>(repStride, minStride);
		uint64_t rawSize = effectiveStride * static_cast<uint64_t>(dh);
		if (rawSize == 0 || rawSize > kMaxRawVideoFrameBytes)
			return;
		uint32_t stride = static_cast<uint32_t>(effectiveStride);
		std::vector<uint8_t> raw(static_cast<size_t>(rawSize), 0);
		int64 count = 1;
		media_header mh = {};
		if (track->ReadFrames(raw.data(), &count, &mh) != B_OK || count <= 0)
			return;

		std::vector<uint8_t> bgra(
			static_cast<size_t>(kMaxCoverArtDim) * static_cast<size_t>(kMaxCoverArtDim) * 4U, 0);
		uint32_t outW = 0;
		uint32_t outH = 0;
		if (renku_ql::convert_bitmap_to_bgra(cs, raw.data(), stride, raw.size(), dw, dh,
			kMaxCoverArtDim, bgra.data(), bgra.size(), &outW, &outH) == 0
			&& outW > 0 && outH > 0) {
			bgra.resize(static_cast<size_t>(outW) * static_cast<size_t>(outH) * 4U);
			fArtworkBgra = std::move(bgra);
			fArtworkW = outW;
			fArtworkH = outH;
		}
	}

	void InitSoundPlayer()
	{
		media_raw_audio_format fmt = {};
		fmt.frame_rate = static_cast<float>(fAudioSampleRate);
		fmt.channel_count = 2;
		fmt.format = media_raw_audio_format::B_AUDIO_FLOAT;
		fmt.byte_order = B_MEDIA_HOST_ENDIAN;
		fmt.buffer_size = 4096; // 512 stereo float frames (~11.6 ms at 44.1 kHz)

		BSoundPlayer* sp = new (std::nothrow) BSoundPlayer(
			&fmt, "RenkuQuickLook Audio", &RenkuMediaSession::SoundPlayCallback, nullptr, this);
		if (sp == nullptr || sp->InitCheck() != B_OK) {
			delete sp;
			fSoundPlayer = nullptr;
			return;
		}
		sp->SetHasData(false);
		if (sp->Start() != B_OK) {
			delete sp;
			fSoundPlayer = nullptr;
			return;
		}
		std::lock_guard<std::mutex> plock(fPlayerMutex);
		fSoundPlayer = sp;
		fSoundPlayerActive.store(true, std::memory_order_release);
	}

	static void SoundPlayCallback(void* cookie, void* buffer, size_t size,
		const media_raw_audio_format& format)
	{
		auto* self = static_cast<RenkuMediaSession*>(cookie);
		if (self == nullptr || buffer == nullptr || size == 0)
			return;
		if (format.format != media_raw_audio_format::B_AUDIO_FLOAT || format.channel_count != 2) {
			std::memset(buffer, 0, size);
			return;
		}
		float outRate = (std::isfinite(format.frame_rate) && format.frame_rate >= 4000.0f)
			? format.frame_rate
			: static_cast<float>(self->fAudioSampleRate);
		self->FillAudioBuffer(static_cast<float*>(buffer), size / (sizeof(float) * 2), outRate);
	}

	void FillAudioBuffer(float* outStereo, size_t outFrames, float outSampleRate)
	{
		if (!fPlaying.load(std::memory_order_acquire)) {
			std::memset(outStereo, 0, outFrames * sizeof(float) * 2);
			return;
		}
		float rate = fRate.load(std::memory_order_acquire);
		float vol = fVolume.load(std::memory_order_acquire);
		float srcToOut = (outSampleRate > 0.0f && fAudioSampleRate > 0)
			? (static_cast<float>(fAudioSampleRate) / outSampleRate)
			: 1.0f;
		float resampleStep = rate * srcToOut;
		double consumed = 0.0;
		bool reachedEnd = false;
		{
			std::lock_guard<std::mutex> alock(fAudioMutex);
			consumed = fAudioRing.read_resampled(outStereo, outFrames, resampleStep, vol);
			if (fAudioEof.load(std::memory_order_acquire) && fAudioRing.available_frames() == 0)
				reachedEnd = true;
		}
		if (consumed > 0.0 && fAudioSampleRate > 0) {
			int64_t deltaUs = static_cast<int64_t>(
				(consumed * 1000000.0) / static_cast<double>(fAudioSampleRate));
			int64_t nextUs = fClockUs.fetch_add(deltaUs, std::memory_order_acq_rel) + deltaUs;
			if (fDurationUs > 0 && nextUs > fDurationUs)
				fClockUs.store(fDurationUs, std::memory_order_release);
		}
		if (reachedEnd && fVideoTrack == nullptr) {
			fPlaying.store(false, std::memory_order_release);
			fFinished.store(true, std::memory_order_release);
			if (fDurationUs > 0)
				fClockUs.store(fDurationUs, std::memory_order_release);
		}
	}

	bool PrefillAudioRing()
	{
		if (fAudioTrack == nullptr || fAudioEof.load(std::memory_order_acquire))
			return false;

		size_t freeSpace = 0;
		{
			std::lock_guard<std::mutex> alock(fAudioMutex);
			freeSpace = fAudioRing.free_frames();
		}
		size_t maxPerRead = fAudioBufSize / fAudioFrameBytes;
		if (freeSpace < maxPerRead)
			return false;

		int64 frameCount = 0;
		media_header mh = {};
		status_t st = fAudioTrack->ReadFrames(fRawAudioBuf.data(), &frameCount, &mh);
		if (st != B_OK || frameCount <= 0) {
			fAudioEof.store(true, std::memory_order_release);
			return false;
		}
		size_t clampedFrames = std::min<size_t>(static_cast<size_t>(frameCount), maxPerRead);
		std::lock_guard<std::mutex> alock(fAudioMutex);
		fAudioRing.write_pcm(fRawAudioBuf.data(), clampedFrames, fAudioChannels, fAudioFormat);
		return true;
	}

	bool DecodeAndPublishVideoFrame(bool publishNow, int64_t* outPtsUs)
	{
		if (fVideoTrack == nullptr)
			return false;
		int64 count = 1;
		media_header mh = {};
		status_t st = fVideoTrack->ReadFrames(fRawVideoBuf.data(), &count, &mh);
		if (st != B_OK || count <= 0) {
			fVideoEof.store(true, std::memory_order_release);
			return false;
		}
		int64_t pts = mh.start_time;
		if (pts <= 0) {
			int64 curFrame = fVideoTrack->CurrentFrame();
			if (curFrame > 0 && fVideoFps > 0.1f) {
				pts = static_cast<int64_t>(
					(static_cast<double>(curFrame - 1) / static_cast<double>(fVideoFps))
					* 1000000.0);
			}
		}
		if (outPtsUs != nullptr)
			*outPtsUs = pts;

		if (publishNow)
			PublishRawVideoBuffer();
		return true;
	}

	void PublishRawVideoBuffer()
	{
		uint32_t outW = 0;
		uint32_t outH = 0;
		int32_t rc = renku_ql::convert_bitmap_to_bgra(
			static_cast<uint32_t>(fVideoColorSpace),
			fRawVideoBuf.data(),
			fVideoStride,
			fRawVideoBuf.size(),
			fVideoWidth,
			fVideoHeight,
			fMaxVideoDim,
			fStagingBgra.data(),
			fStagingBgra.size(),
			&outW,
			&outH);
		if (rc == 0 && outW > 0 && outH > 0) {
			size_t used = static_cast<size_t>(outW) * static_cast<size_t>(outH) * 4U;
			std::lock_guard<std::mutex> flock(fFrameMutex);
			fLatestFrame.assign(fStagingBgra.begin(), fStagingBgra.begin() + used);
			fLatestW = outW;
			fLatestH = outH;
			fFrameGen++;
		}
	}

	void HandlePendingSeek(int64_t targetUs)
	{
		fAudioEof.store(false, std::memory_order_release);
		fVideoEof.store(false, std::memory_order_release);
		fHasQueuedVideo = false;

		if (fAudioTrack != nullptr) {
			bigtime_t t = targetUs;
			fAudioTrack->SeekToTime(&t, B_MEDIA_SEEK_CLOSEST_BACKWARD);
			{
				std::lock_guard<std::mutex> alock(fAudioMutex);
				fAudioRing.clear();
			}
			for (int i = 0; i < 4; ++i) {
				if (!PrefillAudioRing())
					break;
			}
		}

		if (fVideoTrack != nullptr) {
			bigtime_t vt = targetUs;
			fVideoTrack->SeekToTime(&vt, B_MEDIA_SEEK_CLOSEST_BACKWARD);
			// Decode keyframe (and fast-forward up to 48 frames max to reach exact targetUs).
			int64_t pts = 0;
			bool gotAny = false;
			for (int step = 0; step < 48; ++step) {
				if (!DecodeAndPublishVideoFrame(false, &pts))
					break;
				gotAny = true;
				if (pts + 15000 >= targetUs)
					break;
			}
			if (gotAny)
				PublishRawVideoBuffer();
		}

		fClockUs.store(targetUs, std::memory_order_release);
		fLastWallUs = system_time();
	}

	void DecodeLoop()
	{
		while (true) {
			bool shouldQuit = false;
			bool playing = false;
			bool doSeek = false;
			int64_t seekTarget = 0;

			{
				std::unique_lock<std::mutex> lock(fCtrlMutex);
				if (fQuit)
					return;
				if (!fSeekPending && !fPlaying.load(std::memory_order_acquire)) {
					fCtrlCv.wait(lock, [this]() {
						return fQuit || fSeekPending || fPlaying.load(std::memory_order_acquire);
					});
				}
				shouldQuit = fQuit;
				playing = fPlaying.load(std::memory_order_acquire);
				if (fSeekPending) {
					doSeek = true;
					seekTarget = fSeekTargetUs;
					fSeekPending = false;
				}
			}

			if (shouldQuit)
				return;

			if (doSeek) {
				HandlePendingSeek(seekTarget);
				continue;
			}

			if (!playing)
				continue;

			// Advance monotonic wall clock when BSoundPlayer is not driving audio clock.
			bool audioDrivingClock = (fSoundPlayerActive.load(std::memory_order_acquire)
				&& fAudioTrack != nullptr
				&& !fAudioEof.load(std::memory_order_acquire));
			bigtime_t now = system_time();
			if (!audioDrivingClock) {
				bigtime_t dt = std::clamp<bigtime_t>(now - fLastWallUs, 0, 100000);
				float rate = fRate.load(std::memory_order_acquire);
				int64_t adv = static_cast<int64_t>(static_cast<double>(dt) * static_cast<double>(rate));
				if (adv > 0) {
					int64_t next = fClockUs.fetch_add(adv, std::memory_order_acq_rel) + adv;
					if (fDurationUs > 0 && next >= fDurationUs) {
						fClockUs.store(fDurationUs, std::memory_order_release);
						if (fVideoTrack == nullptr || fVideoEof.load(std::memory_order_acquire)) {
							fPlaying.store(false, std::memory_order_release);
							fFinished.store(true, std::memory_order_release);
							continue;
						}
					}
				}
			}
			fLastWallUs = now;

			// Top up audio ring buffer (up to 4 chunks per tick so seeks stay snappy).
			if (fAudioTrack != nullptr && !fAudioEof.load(std::memory_order_acquire)) {
				for (int i = 0; i < 4; ++i) {
					if (!PrefillAudioRing())
						break;
				}
			}

			// Decode and present video frames paced to master clock.
			if (fVideoTrack != nullptr && !fVideoEof.load(std::memory_order_acquire)) {
				if (!fHasQueuedVideo) {
					if (DecodeAndPublishVideoFrame(false, &fQueuedVideoPtsUs)) {
						fHasQueuedVideo = true;
					}
				}
				int64_t clockUs = fClockUs.load(std::memory_order_acquire);
				if (fHasQueuedVideo && fQueuedVideoPtsUs <= clockUs + 8000) {
					// If lagging >200ms behind audio, skip converting intermediate frames.
					int skipped = 0;
					while (fHasQueuedVideo && fQueuedVideoPtsUs + 200000 < clockUs && skipped < 4) {
						fHasQueuedVideo = DecodeAndPublishVideoFrame(false, &fQueuedVideoPtsUs);
						skipped++;
					}
					if (fHasQueuedVideo) {
						PublishRawVideoBuffer();
						fHasQueuedVideo = false;
					}
				}
			}

			// Check unified end-of-stream.
			bool audioDone = (fAudioTrack == nullptr)
				|| (fAudioEof.load(std::memory_order_acquire)
					&& ([this]() {
						std::lock_guard<std::mutex> alock(fAudioMutex);
						return fAudioRing.available_frames() == 0;
					})());
			bool videoDone = (fVideoTrack == nullptr)
				|| (fVideoEof.load(std::memory_order_acquire) && !fHasQueuedVideo);
			if (audioDone && videoDone) {
				fPlaying.store(false, std::memory_order_release);
				fFinished.store(true, std::memory_order_release);
				if (fDurationUs > 0)
					fClockUs.store(fDurationUs, std::memory_order_release);
				continue;
			}

			// Short interruptible sleep (5 ms) so playback stays smooth and seeks wake immediately.
			std::unique_lock<std::mutex> lock(fCtrlMutex);
			fCtrlCv.wait_for(lock, std::chrono::milliseconds(5), [this]() {
				return fQuit || fSeekPending || !fPlaying.load(std::memory_order_acquire);
			});
		}
	}

	BMediaFile* fFile;
	BMediaTrack* fVideoTrack;
	BMediaTrack* fAudioTrack;
	std::mutex fPlayerMutex;
	BSoundPlayer* fSoundPlayer;
	std::atomic<bool> fSoundPlayerActive{false};
	RenkuMediaInfo fInfo;

	uint32_t fMaxVideoDim;
	uint32_t fVideoWidth;
	uint32_t fVideoHeight;
	uint32_t fVideoStride;
	color_space fVideoColorSpace;
	float fVideoFps;
	int64 fVideoFrameCount;

	uint32_t fAudioSampleRate;
	uint32_t fAudioChannels;
	uint32_t fAudioFormat;
	size_t fAudioBufSize;
	size_t fAudioFrameBytes;
	int64_t fDurationUs;

	std::vector<uint8_t> fRawVideoBuf;
	std::vector<uint8_t> fStagingBgra;
	std::vector<uint8_t> fRawAudioBuf;

	std::mutex fAudioMutex;
	renku_ql::AudioRingBuffer fAudioRing;

	std::atomic<bool> fPlaying;
	std::atomic<bool> fFinished;
	std::atomic<float> fVolume;
	std::atomic<float> fRate;
	std::atomic<int64_t> fClockUs;
	std::atomic<bool> fAudioEof;
	std::atomic<bool> fVideoEof;

	std::mutex fCtrlMutex;
	std::condition_variable fCtrlCv;
	bool fQuit;
	bool fSeekPending;
	int64_t fSeekTargetUs;

	std::mutex fFrameMutex;
	std::vector<uint8_t> fLatestFrame;
	uint32_t fLatestW;
	uint32_t fLatestH;
	uint64_t fFrameGen;

	std::vector<uint8_t> fArtworkBgra;
	uint32_t fArtworkW;
	uint32_t fArtworkH;

	bool fHasQueuedVideo;
	int64_t fQueuedVideoPtsUs;
	bigtime_t fLastWallUs;

	std::thread fThread;
};

} // namespace

extern "C" {

void*
renku_ql_media_open(const char* path, uint32_t max_video_dim, RenkuMediaInfo* out_info)
{
	auto* session = new (std::nothrow) RenkuMediaSession();
	if (session == nullptr)
		return nullptr;
	if (!session->Open(path, max_video_dim, out_info)) {
		delete session;
		return nullptr;
	}
	return session;
}

void
renku_ql_media_close(void* handle)
{
	auto* session = static_cast<RenkuMediaSession*>(handle);
	delete session;
}

void
renku_ql_media_set_playing(void* handle, int32_t playing)
{
	auto* session = static_cast<RenkuMediaSession*>(handle);
	if (session != nullptr)
		session->SetPlaying(playing != 0);
}

void
renku_ql_media_seek(void* handle, int64_t target_us)
{
	auto* session = static_cast<RenkuMediaSession*>(handle);
	if (session != nullptr)
		session->Seek(target_us);
}

void
renku_ql_media_set_volume(void* handle, float volume)
{
	auto* session = static_cast<RenkuMediaSession*>(handle);
	if (session != nullptr)
		session->SetVolume(volume);
}

void
renku_ql_media_set_rate(void* handle, float rate)
{
	auto* session = static_cast<RenkuMediaSession*>(handle);
	if (session != nullptr)
		session->SetRate(rate);
}

int32_t
renku_ql_media_poll_state(void* handle, RenkuMediaState* out_state)
{
	auto* session = static_cast<RenkuMediaSession*>(handle);
	if (session == nullptr || out_state == nullptr)
		return -1;
	session->PollState(out_state);
	return 0;
}

int32_t
renku_ql_media_copy_frame(void* handle, uint64_t last_gen, uint8_t* out_bgra,
	uint32_t out_cap, uint32_t* out_w, uint32_t* out_h, uint64_t* out_gen)
{
	auto* session = static_cast<RenkuMediaSession*>(handle);
	if (session == nullptr)
		return -1;
	return session->CopyFrame(last_gen, out_bgra, out_cap, out_w, out_h, out_gen);
}

int32_t
renku_ql_media_copy_artwork(void* handle, uint8_t* out_bgra, uint32_t out_cap,
	uint32_t* out_w, uint32_t* out_h)
{
	auto* session = static_cast<RenkuMediaSession*>(handle);
	if (session == nullptr)
		return -1;
	return session->CopyArtwork(out_bgra, out_cap, out_w, out_h);
}

void
renku_ql_media_shutdown_all_players(void)
{
	std::lock_guard<std::mutex> lock(sActiveSessionsMutex);
	for (RenkuMediaSession* s : sActiveSessions) {
		if (s != nullptr)
			s->ShutdownSoundPlayerOnly();
	}
}

} // extern "C"
