import 'dart:async';
import 'dart:convert';
import 'dart:io';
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

const Duration _kClipboardToolTimeout = Duration(seconds: 3);

const List<String> _kPreferredImageMimes = [
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/bmp',
  'image/gif',
];

const Set<String> _kSupportedImageExtensions = {
  '.png',
  '.jpg',
  '.jpeg',
  '.webp',
  '.gif',
  '.bmp',
};

bool _hasImageExtension(String path) {
  final lower = path.toLowerCase();
  for (final ext in _kSupportedImageExtensions) {
    if (lower.endsWith(ext)) return true;
  }
  return false;
}

Future<ProcessResult?> _runBounded(
  String executable,
  List<String> arguments, {
  Encoding? stdoutEncoding,
}) async {
  try {
    return await Process.run(
      executable,
      arguments,
      stdoutEncoding: stdoutEncoding,
    ).timeout(_kClipboardToolTimeout);
  } catch (_) {
    return null;
  }
}

/// Attempts to read raw image bytes from the native desktop OS clipboard
/// (Wayland `wl-paste`, X11 `xclip`, macOS `pngpaste`/`osascript`, Windows
/// PowerShell `Clipboard.GetImage()`). Returns `null` cleanly when no image is
/// present or the platform tool is unavailable.
Future<OsClipboardImage?> readOsClipboardImageBytes() async {
  if (Platform.isLinux) {
    return _readLinuxClipboardImage();
  }
  if (Platform.isMacOS) {
    return _readMacOsClipboardImage();
  }
  if (Platform.isWindows) {
    return _readWindowsClipboardImage();
  }
  return null;
}

Future<OsClipboardImage?> _readLinuxClipboardImage() async {
  final wayland = Platform.environment['WAYLAND_DISPLAY'];
  if (wayland != null && wayland.isNotEmpty) {
    final typesRes = await _runBounded('wl-paste', const [
      '--list-types',
    ], stdoutEncoding: utf8);
    if (typesRes != null && typesRes.exitCode == 0) {
      final types = (typesRes.stdout as String)
          .split('\n')
          .map((s) => s.trim().toLowerCase())
          .toSet();
      for (final mime in _kPreferredImageMimes) {
        if (!types.contains(mime)) continue;
        final dataRes = await _runBounded('wl-paste', [
          '--no-newline',
          '--type',
          mime,
        ], stdoutEncoding: null);
        if (dataRes != null && dataRes.exitCode == 0) {
          final bytes = Uint8List.fromList(dataRes.stdout as List<int>);
          if (bytes.isNotEmpty) {
            return OsClipboardImage(bytes: bytes, mimeType: mime);
          }
        }
      }
    }
  }

  final targetsRes = await _runBounded('xclip', const [
    '-selection',
    'clipboard',
    '-t',
    'TARGETS',
    '-o',
  ], stdoutEncoding: utf8);
  if (targetsRes != null && targetsRes.exitCode == 0) {
    final targets = (targetsRes.stdout as String)
        .split('\n')
        .map((s) => s.trim().toLowerCase())
        .toSet();
    for (final mime in _kPreferredImageMimes) {
      if (!targets.contains(mime)) continue;
      final dataRes = await _runBounded('xclip', [
        '-selection',
        'clipboard',
        '-t',
        mime,
        '-o',
      ], stdoutEncoding: null);
      if (dataRes != null && dataRes.exitCode == 0) {
        final bytes = Uint8List.fromList(dataRes.stdout as List<int>);
        if (bytes.isNotEmpty) {
          return OsClipboardImage(bytes: bytes, mimeType: mime);
        }
      }
    }
  }
  return null;
}

Future<OsClipboardImage?> _readMacOsClipboardImage() async {
  final pngPaste = await _runBounded('pngpaste', const [
    '-',
  ], stdoutEncoding: null);
  if (pngPaste != null && pngPaste.exitCode == 0) {
    final bytes = Uint8List.fromList(pngPaste.stdout as List<int>);
    if (bytes.isNotEmpty) {
      return OsClipboardImage(bytes: bytes, mimeType: 'image/png');
    }
  }

  final tmpDir = await Directory.systemTemp.createTemp('od_clip_');
  final tmpFile = File('${tmpDir.path}/clipboard.png');
  try {
    final script =
        'try\n'
        '  set d to the clipboard as «class PNGf»\n'
        '  set f to open for access POSIX file "${tmpFile.path}" with write permission\n'
        '  set eof of f to 0\n'
        '  write d to f\n'
        '  close access f\n'
        'on error\n'
        '  return "EMPTY"\n'
        'end try';
    final res = await _runBounded('osascript', [
      '-e',
      script,
    ], stdoutEncoding: utf8);
    if (res != null && res.exitCode == 0 && await tmpFile.exists()) {
      final bytes = await tmpFile.readAsBytes();
      if (bytes.isNotEmpty) {
        return OsClipboardImage(bytes: bytes, mimeType: 'image/png');
      }
    }
  } finally {
    try {
      await tmpDir.delete(recursive: true);
    } catch (_) {}
  }
  return null;
}

Future<OsClipboardImage?> _readWindowsClipboardImage() async {
  const script =
      'Add-Type -AssemblyName System.Windows.Forms; '
      'Add-Type -AssemblyName System.Drawing; '
      '\$img = [System.Windows.Forms.Clipboard]::GetImage(); '
      'if (\$null -ne \$img) { '
      '  \$ms = New-Object System.IO.MemoryStream; '
      '  \$img.Save(\$ms, [System.Drawing.Imaging.ImageFormat]::Png); '
      '  [Convert]::ToBase64String(\$ms.ToArray()); '
      '}';
  final res = await _runBounded('powershell', const [
    '-NoProfile',
    '-NonInteractive',
    '-STA',
    '-Command',
    script,
  ], stdoutEncoding: utf8);
  if (res != null && res.exitCode == 0) {
    final encoded = (res.stdout as String).trim();
    if (encoded.isNotEmpty) {
      try {
        final bytes = base64Decode(encoded);
        if (bytes.isNotEmpty) {
          return OsClipboardImage(bytes: bytes, mimeType: 'image/png');
        }
      } catch (_) {}
    }
  }
  return null;
}

/// Resolves a single `file://` URI or local path string (e.g. from clipboard
/// text/uri-list or drag-and-drop) into an existing local image file path.
String? resolveLocalImagePathFromText(String raw) {
  var trimmed = raw.trim();
  if (trimmed.isEmpty) return null;
  if ((trimmed.startsWith('"') && trimmed.endsWith('"')) ||
      (trimmed.startsWith("'") && trimmed.endsWith("'"))) {
    trimmed = trimmed.substring(1, trimmed.length - 1).trim();
  }
  if (trimmed.isEmpty) return null;

  String candidatePath;
  if (trimmed.toLowerCase().startsWith('file://')) {
    try {
      candidatePath = Uri.parse(trimmed).toFilePath();
    } catch (_) {
      return null;
    }
  } else {
    candidatePath = trimmed;
  }
  if (!_hasImageExtension(candidatePath)) return null;
  final file = File(candidatePath);
  if (!file.existsSync()) return null;
  return file.path;
}

Future<LocalFileStatSnapshot> statLocalFile(String path) async {
  final stat = await FileStat.stat(path);
  return LocalFileStatSnapshot(
    exists: stat.type != FileSystemEntityType.notFound,
    isFile: stat.type == FileSystemEntityType.file,
    size: stat.size,
    modifiedMs: stat.modified.millisecondsSinceEpoch,
  );
}

Future<Uint8List> readDesktopLocalFileBytes(String path) =>
    File(path).readAsBytes();

Future<List<String>> listLocalDirectoryImagePaths(String dirPath) async {
  final dir = Directory(dirPath);
  if (!await dir.exists()) return const [];
  final out = <String>[];
  await for (final entity in dir.list(followLinks: false)) {
    if (entity is File && _hasImageExtension(entity.path)) {
      out.add(entity.path);
    }
  }
  out.sort();
  return List.unmodifiable(out);
}

Stream<String> watchLocalDirectoryPaths(String dirPath) {
  final dir = Directory(dirPath);
  return dir
      .watch(events: FileSystemEvent.create | FileSystemEvent.modify)
      .map((ev) => ev.path)
      .where(_hasImageExtension);
}
