// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

#include <Application.h>
#include <Entry.h>
#include <MimeType.h>
#include <stdio.h>

int
main()
{
	BApplication app("application/x-vnd.RenkuOS-QuickLookMimeSetup");

	const char* kSig = "application/x-vnd.RenkuOS-QuickLook";
	const char* kAppPath = "/boot/system/apps/QuickLook";

	BEntry entry(kAppPath, true);
	entry_ref ref;
	if (entry.InitCheck() != B_OK || !entry.IsFile() || entry.GetRef(&ref) != B_OK) {
		fprintf(stderr, "[WARN] QuickLook binary not found at %s\n", kAppPath);
		return 1;
	}

	BMimeType mime(kSig);
	if (mime.InitCheck() != B_OK)
		return 1;
	if (!mime.IsInstalled())
		mime.Install();
	if (mime.SetAppHint(&ref) != B_OK) {
		fprintf(stderr, "[WARN] Failed to set app hint for %s -> %s\n", kSig, kAppPath);
		return 1;
	}
	printf("[OK] Registered app hint %s -> %s\n", kSig, kAppPath);
	return 0;
}
