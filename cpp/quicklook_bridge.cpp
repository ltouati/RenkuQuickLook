/*
 * Copyright 2026, RenkuOS Contributors.
 * SPDX-License-Identifier: MIT
 *
 * Native RenkuOS / Haiku C-ABI bridge for RenkuQuickLook:
 * 1. Image decoding via BTranslationRoster / BTranslationUtils (PNG, JPEG,
 *    WebP, AVIF, JXL, RAW, HEIC, HVIF, PSD, TIFF, GIF, BMP, PDFium, etc.)
 * 2. MIME type & bounded BFS extended attribute inspection (BNode / BNodeInfo)
 * 3. Live Tracker Space-bar & selection IPC ('qltg', 'qlup', B_REFS_RECEIVED)
 *    via a BMessageFilter attached to be_app (no second BApplication needed).
 */

#include "color_convert.h"

#include <Application.h>
#include <Bitmap.h>
#include <BitmapStream.h>
#include <Clipboard.h>
#include <DataIO.h>
#include <Entry.h>
#include <File.h>
#include <Locker.h>
#include <Message.h>
#include <MessageFilter.h>
#include <Messenger.h>
#include <MimeType.h>
#include <Node.h>
#include <NodeInfo.h>
#include <OS.h>
#include <Path.h>
#include <Roster.h>
#include <TranslatorRoster.h>
#include <TypeConstants.h>
#include <fs_attr.h>

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <fcntl.h>
#include <memory>
#include <new>
#include <set>
#include <string>
#include <sys/stat.h>
#include <unistd.h>

extern "C" {

void renku_ql_media_shutdown_all_players(void);

} // extern "C"

namespace {

static constexpr uint32_t kMaxPreviewDim = 2048;
static constexpr size_t kMaxIpcEvents = 32;

struct IpcEvent {
	int32_t     kind; // 1 = toggle ('qltg'), 2 = update ('qlup' / B_REFS_RECEIVED)
	std::string path;
};

static BLocker sIpcLock("renku_ql_ipc");
static std::deque<IpcEvent> sIpcQueue;
static BMessageFilter* sIpcFilter = nullptr;
static std::atomic<sem_id> sIpcSem{-1};

static const uint32 kMsgQuickLookToggle = 'qltg';
static const uint32 kMsgQuickLookUpdate = 'qlup';

static bool
extract_first_path(const BMessage* msg, std::string& outPath)
{
	if (msg == nullptr)
		return false;
	const char* direct = nullptr;
	if (msg->FindString("path", &direct) == B_OK && direct != nullptr
		&& direct[0] != '\0') {
		outPath = direct;
		return true;
	}
	entry_ref ref;
	if (msg->FindRef("refs", &ref) == B_OK) {
		BEntry entry(&ref, true);
		if (entry.InitCheck() != B_OK)
			entry.SetTo(&ref, false);
		BPath path;
		if (entry.InitCheck() == B_OK && entry.GetPath(&path) == B_OK
			&& path.Path() != nullptr) {
			outPath = path.Path();
			return true;
		}
	}
	int32 argc = 0;
	if (msg->what == B_ARGV_RECEIVED && msg->FindInt32("argc", &argc) == B_OK
		&& argc > 1) {
		const char* cwd = nullptr;
		msg->FindString("cwd", &cwd);
		bool endOfOpts = false;
		for (int32 i = 1; i < argc; ++i) {
			const char* arg = nullptr;
			if (msg->FindString("argv", i, &arg) != B_OK || arg == nullptr
				|| arg[0] == '\0') {
				continue;
			}
			if (!endOfOpts) {
				if (std::strcmp(arg, "--") == 0) {
					endOfOpts = true;
					continue;
				}
				if (std::strcmp(arg, "--locale") == 0
					|| std::strcmp(arg, "--page") == 0
					|| std::strcmp(arg, "--headless-frames") == 0) {
					++i;
					continue;
				}
				if (arg[0] == '-')
					continue;
			}
			if (arg[0] == '/' || cwd == nullptr || cwd[0] == '\0') {
				outPath = arg;
			} else {
				outPath = std::string(cwd) + "/" + arg;
			}
			return true;
		}
	}
	return false;
}

class QuickLookIpcFilter : public BMessageFilter {
public:
	QuickLookIpcFilter()
		:
		BMessageFilter(B_ANY_DELIVERY, B_ANY_SOURCE)
	{
	}

	filter_result Filter(BMessage* message, BHandler** /*target*/) override
	{
		if (message == nullptr)
			return B_DISPATCH_MESSAGE;

		if (message->what == B_QUIT_REQUESTED) {
			renku_ql_media_shutdown_all_players();
			return B_DISPATCH_MESSAGE;
		}

		int32_t kind = 0;
		if (message->what == kMsgQuickLookToggle) {
			kind = 1;
		} else if (message->what == kMsgQuickLookUpdate
			|| message->what == B_REFS_RECEIVED
			|| message->what == B_ARGV_RECEIVED) {
			kind = 2;
		} else {
			return B_DISPATCH_MESSAGE;
		}

		std::string path;
		extract_first_path(message, path);
		bool pushed = false;
		if (sIpcLock.Lock()) {
			if (sIpcQueue.size() < kMaxIpcEvents) {
				sIpcQueue.push_back(IpcEvent{kind, std::move(path)});
				pushed = true;
			}
			sIpcLock.Unlock();
		}
		if (pushed) {
			sem_id sem = sIpcSem.load(std::memory_order_acquire);
			if (sem >= 0)
				release_sem_etc(sem, 1, B_DO_NOT_RESCHEDULE);
		}
		return B_SKIP_MESSAGE;
	}
};

} // namespace

extern "C" {

int32_t
renku_ql_decode_image_bgra(const char* path, uint32_t max_dim,
	uint8_t* out_bgra, uint32_t out_cap, uint32_t* out_w, uint32_t* out_h,
	char* out_format, uint32_t format_cap)
{
	if (out_w != nullptr)
		*out_w = 0;
	if (out_h != nullptr)
		*out_h = 0;
	if (out_format != nullptr && format_cap > 0)
		out_format[0] = '\0';

	if (be_app == nullptr || path == nullptr || out_bgra == nullptr
		|| out_w == nullptr || out_h == nullptr || max_dim == 0
		|| max_dim > kMaxPreviewDim) {
		return -1;
	}

	static constexpr off_t kMaxTranslatorFileBytes = 64LL * 1024LL * 1024LL;
	int fd = ::open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
	if (fd < 0)
		return -2;
	struct stat st = {};
	if (::fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)
		|| st.st_size <= 0 || st.st_size > kMaxTranslatorFileBytes) {
		::close(fd);
		return -2;
	}
	size_t fileSize = static_cast<size_t>(st.st_size);
	std::unique_ptr<uint8_t[]> fileBuf(new (std::nothrow) uint8_t[fileSize]);
	if (!fileBuf) {
		::close(fd);
		return -2;
	}
	size_t totalRead = 0;
	while (totalRead < fileSize) {
		ssize_t n = ::read(fd, fileBuf.get() + totalRead, fileSize - totalRead);
		if (n < 0) {
			if (errno == EINTR)
				continue;
			::close(fd);
			return -2;
		}
		if (n == 0)
			break;
		totalRead += static_cast<size_t>(n);
	}
	::close(fd);
	if (totalRead == 0)
		return -2;

	BMemoryIO file(fileBuf.get(), totalRead);

	BTranslatorRoster* roster = BTranslatorRoster::Default();
	if (roster == nullptr)
		return -3;

	translator_info info = {};
	if (roster->Identify(&file, nullptr, &info, 0, nullptr, B_TRANSLATOR_BITMAP) != B_OK)
		return -4;

	if (out_format != nullptr && format_cap > 0 && info.name[0] != '\0')
		strlcpy(out_format, info.name, format_cap);

	file.Seek(0, SEEK_SET);
	BBitmapStream stream;
	if (roster->Translate(&file, &info, nullptr, &stream, B_TRANSLATOR_BITMAP) != B_OK)
		return -5;

	BBitmap* bitmap = nullptr;
	if (stream.DetachBitmap(&bitmap) != B_OK || bitmap == nullptr)
		return -6;

	uint32_t srcW = static_cast<uint32_t>(std::max(0, bitmap->Bounds().IntegerWidth() + 1));
	uint32_t srcH = static_cast<uint32_t>(std::max(0, bitmap->Bounds().IntegerHeight() + 1));
	if (srcW == 0 || srcH == 0 || bitmap->Bits() == nullptr) {
		delete bitmap;
		return -7;
	}

	// If translator returned an exotic paletted/1-bit color space (e.g. B_CMAP8),
	// convert via Haiku's native BBitmap::ImportBits into B_RGBA32.
	if (renku_ql::bytes_per_pixel(static_cast<uint32_t>(bitmap->ColorSpace())) == 0) {
		BBitmap* converted = new (std::nothrow) BBitmap(bitmap->Bounds(), B_RGBA32);
		if (converted == nullptr || converted->InitCheck() != B_OK
			|| converted->ImportBits(bitmap) != B_OK) {
			delete converted;
			delete bitmap;
			return -7;
		}
		delete bitmap;
		bitmap = converted;
	}

	int32 srcStride = bitmap->BytesPerRow();
	int32 bitsLen = bitmap->BitsLength();
	if (srcStride <= 0 || bitsLen <= 0) {
		delete bitmap;
		return -9;
	}

	int32_t rc = renku_ql::convert_bitmap_to_bgra(
		static_cast<uint32_t>(bitmap->ColorSpace()),
		static_cast<const uint8_t*>(bitmap->Bits()),
		static_cast<uint32_t>(srcStride),
		static_cast<size_t>(bitsLen),
		srcW, srcH, max_dim, out_bgra, static_cast<size_t>(out_cap),
		out_w, out_h);

	delete bitmap;
	return rc;
}

int32_t
renku_ql_read_mime_and_attrs(const char* path, char* mime_out, uint32_t mime_cap,
	char* attrs_out, uint32_t attrs_cap)
{
	if (mime_out != nullptr && mime_cap > 0)
		mime_out[0] = '\0';
	if (attrs_out != nullptr && attrs_cap > 0)
		attrs_out[0] = '\0';
	if (path == nullptr)
		return -1;

	BNode node(path);
	if (node.InitCheck() != B_OK)
		return -2;

	BNodeInfo info(&node);
	if (info.InitCheck() == B_OK && mime_out != nullptr && mime_cap > 0) {
		char mimeBuf[B_MIME_TYPE_LENGTH] = {};
		if (info.GetType(mimeBuf) == B_OK)
			strlcpy(mime_out, mimeBuf, mime_cap);
	}

	if (attrs_out == nullptr || attrs_cap == 0)
		return 0;

	std::string accum;
	char attrName[B_ATTR_NAME_LENGTH] = {};
	int count = 0;
	while (count < 32 && node.GetNextAttrName(attrName) == B_OK) {
		attr_info ai = {};
		if (node.GetAttrInfo(attrName, &ai) != B_OK)
			continue;
		std::string line(attrName);
		line += "\t";
		if ((ai.type == B_STRING_TYPE || ai.type == B_MIME_STRING_TYPE)
			&& ai.size > 0 && ai.size <= 256) {
			char valBuf[257] = {};
			ssize_t got = node.ReadAttr(attrName, ai.type, 0, valBuf,
				static_cast<size_t>(ai.size));
			if (got > 0) {
				valBuf[got] = '\0';
				for (ssize_t i = 0; i < got; ++i) {
					if (valBuf[i] == '\n' || valBuf[i] == '\r' || valBuf[i] == '\t')
						valBuf[i] = ' ';
				}
				line += valBuf;
			}
		} else if (ai.type == B_INT32_TYPE && ai.size == 4) {
			int32 v = 0;
			if (node.ReadAttr(attrName, ai.type, 0, &v, 4) == 4) {
				char num[32];
				std::snprintf(num, sizeof(num), "%d", static_cast<int>(v));
				line += num;
			}
		} else {
			char desc[48];
			std::snprintf(desc, sizeof(desc), "<%lld bytes>",
				static_cast<long long>(ai.size));
			line += desc;
		}
		line += "\n";
		if (accum.size() + line.size() + 1 >= attrs_cap)
			break;
		accum += line;
		count++;
	}

	strlcpy(attrs_out, accum.c_str(), attrs_cap);
	return 0;
}

int32_t
renku_ql_ipc_install(void)
{
	if (be_app == nullptr)
		return -1;
	if (!be_app->Lock())
		return -2;
	if (sIpcSem.load(std::memory_order_acquire) < 0) {
		sem_id sem = create_sem(0, "renku_ql_ipc_sem");
		if (sem >= 0)
			sIpcSem.store(sem, std::memory_order_release);
	}
	if (sIpcFilter == nullptr) {
		sIpcFilter = new (std::nothrow) QuickLookIpcFilter();
		if (sIpcFilter != nullptr)
			be_app->AddCommonFilter(sIpcFilter);
	}
	be_app->Unlock();
	return sIpcFilter != nullptr ? 0 : -3;
}

int32_t
renku_ql_ipc_wait(uint32_t timeout_ms)
{
	if (sIpcLock.Lock()) {
		bool hasPending = !sIpcQueue.empty();
		sIpcLock.Unlock();
		if (hasPending)
			return 1;
	}
	sem_id sem = sIpcSem.load(std::memory_order_acquire);
	if (sem < 0)
		return -1;
	bigtime_t timeoutUs = static_cast<bigtime_t>(timeout_ms) * 1000LL;
	status_t st = acquire_sem_etc(sem, 1, B_RELATIVE_TIMEOUT, timeoutUs);
	if (st == B_OK) {
		if (sIpcLock.Lock()) {
			bool hasPending = !sIpcQueue.empty();
			sIpcLock.Unlock();
			return hasPending ? 1 : 0;
		}
		return 1;
	}
	if (st == B_TIMED_OUT || st == B_INTERRUPTED)
		return 0;
	return -1;
}

int32_t
renku_ql_ipc_poll(int32_t* out_kind, char* out_path, uint32_t path_cap)
{
	if (out_kind == nullptr || out_path == nullptr || path_cap == 0)
		return 0;
	*out_kind = 0;
	out_path[0] = '\0';

	int32_t found = 0;
	if (sIpcLock.Lock()) {
		if (!sIpcQueue.empty()) {
			IpcEvent ev = std::move(sIpcQueue.front());
			sIpcQueue.pop_front();
			*out_kind = ev.kind;
			strlcpy(out_path, ev.path.c_str(), path_cap);
			found = 1;
		}
		sIpcLock.Unlock();
	}
	return found;
}

void
renku_ql_ipc_remove(void)
{
	sem_id oldSem = sIpcSem.exchange(-1, std::memory_order_acq_rel);
	if (oldSem >= 0)
		delete_sem(oldSem);
	if (be_app != nullptr && sIpcFilter != nullptr && be_app->Lock()) {
		be_app->RemoveCommonFilter(sIpcFilter);
		delete sIpcFilter;
		sIpcFilter = nullptr;
		be_app->Unlock();
	}
}

int32_t
renku_ql_select_in_tracker(const char* path)
{
	if (be_app == nullptr || path == nullptr || path[0] == '\0')
		return -1;

	entry_ref fileRef;
	if (get_ref_for_path(path, &fileRef) != B_OK)
		return -2;

	BPath filePath(path);
	BPath parentPath;
	if (filePath.InitCheck() != B_OK || filePath.GetParent(&parentPath) != B_OK
		|| parentPath.Path() == nullptr) {
		return -3;
	}

	entry_ref dirRef;
	if (get_ref_for_path(parentPath.Path(), &dirRef) != B_OK)
		return -4;

	BMessenger tracker("application/x-vnd.Be-TRAK");
	if (!tracker.IsValid())
		return -5;

	BMessage getWin(B_GET_PROPERTY);
	getWin.AddSpecifier("Folder");
	getWin.AddRef("data", &dirRef);

	BMessage reply;
	if (tracker.SendMessage(&getWin, &reply, 50000, 50000) != B_OK)
		return -6;

	BMessenger windowMessenger;
	if (reply.FindMessenger("window", &windowMessenger) != B_OK
		|| !windowMessenger.IsValid()) {
		return -7;
	}

	BMessage setSel(B_SET_PROPERTY);
	setSel.AddSpecifier("Selection");
	setSel.AddSpecifier("Poses");
	setSel.AddRef("data", &fileRef);
	return windowMessenger.SendMessage(&setSel, static_cast<BHandler*>(nullptr),
		50000) == B_OK ? 0 : -8;
}

int32_t
renku_ql_list_supporting_apps(const char* path, char* out_buf, uint32_t out_cap)
{
	if (out_buf != nullptr && out_cap > 0)
		out_buf[0] = '\0';
	if (be_app == nullptr || be_roster == nullptr || path == nullptr
		|| out_buf == nullptr || out_cap == 0) {
		return -1;
	}

	char mimeBuf[B_MIME_TYPE_LENGTH] = {};
	BNode node(path);
	if (node.InitCheck() == B_OK) {
		BNodeInfo info(&node);
		if (info.InitCheck() == B_OK)
			info.GetType(mimeBuf);
	}
	if (mimeBuf[0] == '\0') {
		BMimeType guessed;
		entry_ref ref;
		if (get_ref_for_path(path, &ref) == B_OK
			&& BMimeType::GuessMimeType(&ref, &guessed) == B_OK
			&& guessed.IsValid()) {
			strlcpy(mimeBuf, guessed.Type(), sizeof(mimeBuf));
		} else if (BMimeType::GuessMimeType(path, &guessed) == B_OK
			&& guessed.IsValid()) {
			strlcpy(mimeBuf, guessed.Type(), sizeof(mimeBuf));
		}
	}
	if (mimeBuf[0] == '\0')
		return 0;

	BMimeType mime(mimeBuf);
	if (!mime.IsValid())
		return 0;

	BMessage appsMsg;
	if (mime.GetSupportingApps(&appsMsg) != B_OK)
		return 0;

	std::string accum;
	std::set<std::string> seen;
	const char* sig = nullptr;
	int count = 0;
	for (int32 i = 0; count < 10 && appsMsg.FindString("applications", i, &sig) == B_OK; ++i) {
		if (sig == nullptr || sig[0] == '\0')
			continue;
		if (std::strcmp(sig, "application/x-vnd.RenkuOS-QuickLook") == 0)
			continue;
		if (!seen.insert(sig).second)
			continue;

		entry_ref appRef;
		if (be_roster->FindApp(sig, &appRef) != B_OK)
			continue;
		BPath appPath(&appRef);
		if (appPath.InitCheck() != B_OK || appPath.Path() == nullptr)
			continue;
		BEntry appEntry(&appRef, true);
		char appName[B_FILE_NAME_LENGTH] = {};
		if (appEntry.InitCheck() != B_OK || appEntry.GetName(appName) != B_OK
			|| appName[0] == '\0') {
			strlcpy(appName, appPath.Leaf(), sizeof(appName));
		}
		std::string line = std::string(appName) + "\t" + sig + "\t" + appPath.Path() + "\n";
		if (accum.size() + line.size() + 1 >= out_cap)
			break;
		accum += line;
		++count;
	}

	strlcpy(out_buf, accum.c_str(), out_cap);
	return count;
}

int32_t
renku_ql_open_with_app(const char* app_sig, const char* file_path)
{
	if (be_app == nullptr || be_roster == nullptr || app_sig == nullptr
		|| app_sig[0] == '\0' || file_path == nullptr || file_path[0] == '\0') {
		return -1;
	}
	entry_ref ref;
	if (get_ref_for_path(file_path, &ref) != B_OK)
		return -2;
	BMessage refsMsg(B_REFS_RECEIVED);
	refsMsg.AddRef("refs", &ref);
	status_t st = be_roster->Launch(app_sig, &refsMsg);
	return (st == B_OK || st == B_ALREADY_RUNNING) ? 0 : -3;
}

int32_t
renku_ql_copy_image_bgra(const uint8_t* bgra, uint32_t width, uint32_t height)
{
	if (be_app == nullptr || be_clipboard == nullptr || bgra == nullptr
		|| width == 0 || height == 0 || width > kMaxPreviewDim
		|| height > kMaxPreviewDim) {
		return -1;
	}

	BBitmap bitmap(BRect(0, 0, static_cast<float>(width - 1),
		static_cast<float>(height - 1)), B_RGBA32);
	if (bitmap.InitCheck() != B_OK || bitmap.Bits() == nullptr)
		return -2;

	int32 dstStride = bitmap.BytesPerRow();
	uint32_t srcStride = width * 4U;
	if (dstStride < static_cast<int32>(srcStride)
		|| static_cast<size_t>(bitmap.BitsLength())
			< static_cast<size_t>(dstStride) * static_cast<size_t>(height)) {
		return -3;
	}
	uint8_t* dst = static_cast<uint8_t*>(bitmap.Bits());
	for (uint32_t y = 0; y < height; ++y) {
		std::memcpy(dst + static_cast<size_t>(y) * static_cast<size_t>(dstStride),
			bgra + static_cast<size_t>(y) * static_cast<size_t>(srcStride),
			srcStride);
	}

	if (!be_clipboard->Lock())
		return -4;

	status_t st = be_clipboard->Clear();
	if (st == B_OK) {
		BMessage* clip = be_clipboard->Data();
		if (clip != nullptr) {
			BMessage archived;
			if (bitmap.Archive(&archived) == B_OK)
				clip->AddMessage("be:bitmap", &archived);

			// Also attach PNG bytes via BTranslatorRoster for web/cross-app paste.
			BTranslatorRoster* roster = BTranslatorRoster::Default();
			if (roster != nullptr) {
				BBitmapStream inStream(&bitmap);
				BMallocIO pngOut;
				if (roster->Translate(&inStream, nullptr, nullptr, &pngOut,
						B_PNG_FORMAT) == B_OK && pngOut.BufferLength() > 0) {
					clip->AddData("image/png", B_MIME_TYPE, pngOut.Buffer(),
						pngOut.BufferLength());
				}
				BBitmap* detached = nullptr;
				inStream.DetachBitmap(&detached);
			}
			st = be_clipboard->Commit();
		} else {
			st = B_ERROR;
		}
	}
	be_clipboard->Unlock();
	return st == B_OK ? 0 : -5;
}

} // extern "C"
