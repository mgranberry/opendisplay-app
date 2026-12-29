import 'dart:typed_data';

/// Result of reading raw image bytes from the OS clipboard.
class OsClipboardImage {
  const OsClipboardImage({required this.bytes, required this.mimeType});

  final Uint8List bytes;
  final String mimeType;
}

/// Stat snapshot of a local file used for partial-write stability checks.
class LocalFileStatSnapshot {
  const LocalFileStatSnapshot({
    required this.exists,
    required this.isFile,
    required this.size,
    required this.modifiedMs,
  });

  final bool exists;
  final bool isFile;
  final int size;
  final int modifiedMs;
}

/// Web-safe stub: browser clipboard/drop intake is handled by
/// `WebImageIntakeDriver`.
Future<OsClipboardImage?> readOsClipboardImageBytes() async => null;

/// Web-safe stub: local filesystem paths are unavailable on Web.
String? resolveLocalImagePathFromText(String raw) => null;

/// Web-safe stub: local file stat is unavailable on Web.
Future<LocalFileStatSnapshot> statLocalFile(String path) async =>
    const LocalFileStatSnapshot(
      exists: false,
      isFile: false,
      size: 0,
      modifiedMs: 0,
    );

/// Web-safe stub: local file reads are unavailable on Web.
Future<Uint8List> readDesktopLocalFileBytes(String path) =>
    Future<Uint8List>.error(
      UnsupportedError('Local file intake is unavailable on Web'),
    );

/// Web-safe stub: directory listing is unavailable on Web.
Future<List<String>> listLocalDirectoryImagePaths(String dirPath) async =>
    const [];

/// Web-safe stub: directory watching is unavailable on Web.
Stream<String> watchLocalDirectoryPaths(String dirPath) => const Stream.empty();
