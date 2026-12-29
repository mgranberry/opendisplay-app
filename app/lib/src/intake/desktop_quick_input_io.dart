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

/// Hard stdout byte cap for raw clipboard image payloads (`OD-44`).
const int kMaxDesktopClipboardImageBytes = 16 * 1024 * 1024;

/// Hard stdout byte cap for small clipboard metadata queries (`--list-types`,
/// `TARGETS`, `osascript` status).
const int kMaxDesktopClipboardTextBytes = 64 * 1024;

/// Hard stdout byte cap for base64-encoded Windows PowerShell clipboard PNGs
/// (16 MiB raw -> ~21.3 MiB base64 + whitespace).
const int kMaxDesktopClipboardBase64Bytes = 24 * 1024 * 1024;

const int _kMaxClipboardStderrBytes = 8 * 1024;

/// Outcome of a bounded desktop clipboard helper subprocess (`OD-44`).
class BoundedClipboardProcessResult {
  const BoundedClipboardProcessResult({
    required this.exitCode,
    required this.stdoutBytes,
    this.timedOut = false,
    this.exceededCap = false,
  });

  final int exitCode;
  final Uint8List stdoutBytes;
  final bool timedOut;
  final bool exceededCap;

  bool get isOk => !timedOut && !exceededCap && exitCode == 0;
}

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

Future<OsClipboardImage?>? _inFlightClipboardRead;

bool _hasImageExtension(String path) {
  final lower = path.toLowerCase();
  for (final ext in _kSupportedImageExtensions) {
    if (lower.endsWith(ext)) return true;
  }
  return false;
}

/// Runs a clipboard helper subprocess via [Process.start] with strict stdout
/// byte capping and explicit `SIGKILL` termination + reaping on timeout or
/// overflow (`OD-44`).
Future<BoundedClipboardProcessResult?> runBoundedClipboardProcess(
  String executable,
  List<String> arguments, {
  Duration timeout = _kClipboardToolTimeout,
  int maxStdoutBytes = kMaxDesktopClipboardImageBytes,
}) async {
  final Process process;
  try {
    process = await Process.start(executable, arguments);
  } catch (_) {
    return null;
  }

  final stdoutBuilder = BytesBuilder(copy: false);
  final stdoutDone = Completer<void>();
  var totalStdout = 0;
  var totalStderr = 0;
  var timedOut = false;
  var exceededCap = false;
  var killed = false;

  late final StreamSubscription<List<int>> stdoutSub;
  late final StreamSubscription<List<int>> stderrSub;

  void terminateProcess() {
    if (killed) return;
    killed = true;
    try {
      process.kill(ProcessSignal.sigkill);
    } catch (_) {}
    if (!stdoutDone.isCompleted) {
      stdoutDone.complete();
    }
  }

  final timer = Timer(timeout, () {
    timedOut = true;
    terminateProcess();
  });

  stdoutSub = process.stdout.listen(
    (chunk) {
      if (killed) return;
      if (totalStdout + chunk.length > maxStdoutBytes) {
        exceededCap = true;
        terminateProcess();
        unawaited(stdoutSub.cancel());
        return;
      }
      stdoutBuilder.add(chunk);
      totalStdout += chunk.length;
    },
    onError: (_) {
      if (!stdoutDone.isCompleted) stdoutDone.complete();
    },
    onDone: () {
      if (!stdoutDone.isCompleted) stdoutDone.complete();
    },
    cancelOnError: true,
  );

  // Drain stderr with a tight cap so the child never deadlocks on a full pipe.
  stderrSub = process.stderr.listen(
    (chunk) {
      totalStderr += chunk.length;
      if (totalStderr > _kMaxClipboardStderrBytes) {
        unawaited(stderrSub.cancel());
      }
    },
    onError: (_) {},
    cancelOnError: true,
  );

  try {
    await stdoutDone.future;
    final exitCode = await process.exitCode.timeout(
      const Duration(seconds: 1),
      onTimeout: () {
        terminateProcess();
        return -1;
      },
    );
    return BoundedClipboardProcessResult(
      exitCode: exitCode,
      stdoutBytes: (timedOut || exceededCap)
          ? Uint8List(0)
          : stdoutBuilder.takeBytes(),
      timedOut: timedOut,
      exceededCap: exceededCap,
    );
  } catch (_) {
    terminateProcess();
    return null;
  } finally {
    timer.cancel();
    unawaited(stdoutSub.cancel());
    unawaited(stderrSub.cancel());
  }
}

/// Attempts to read raw image bytes from the native desktop OS clipboard
/// (Wayland `wl-paste`, X11 `xclip`, macOS `pngpaste`/`osascript`, Windows
/// PowerShell `Clipboard.GetImage()`). Returns `null` cleanly when no image is
/// present or the platform tool is unavailable.
///
/// Overlapping reads coalesce onto the active request so repeated paste
/// triggers cannot accumulate concurrent helper processes.
Future<OsClipboardImage?> readOsClipboardImageBytes() async {
  final existing = _inFlightClipboardRead;
  if (existing != null) return existing;
  final future = _readOsClipboardImageBytesInternal();
  _inFlightClipboardRead = future;
  try {
    return await future;
  } finally {
    if (identical(_inFlightClipboardRead, future)) {
      _inFlightClipboardRead = null;
    }
  }
}

Future<OsClipboardImage?> _readOsClipboardImageBytesInternal() async {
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
    final typesRes = await runBoundedClipboardProcess('wl-paste', const [
      '--list-types',
    ], maxStdoutBytes: kMaxDesktopClipboardTextBytes);
    if (typesRes != null && typesRes.isOk) {
      final types = utf8
          .decode(typesRes.stdoutBytes, allowMalformed: true)
          .split('\n')
          .map((s) => s.trim().toLowerCase())
          .toSet();
      for (final mime in _kPreferredImageMimes) {
        if (!types.contains(mime)) continue;
        final dataRes = await runBoundedClipboardProcess('wl-paste', [
          '--no-newline',
          '--type',
          mime,
        ], maxStdoutBytes: kMaxDesktopClipboardImageBytes);
        if (dataRes != null && dataRes.isOk && dataRes.stdoutBytes.isNotEmpty) {
          return OsClipboardImage(bytes: dataRes.stdoutBytes, mimeType: mime);
        }
      }
    }
  }

  final targetsRes = await runBoundedClipboardProcess('xclip', const [
    '-selection',
    'clipboard',
    '-t',
    'TARGETS',
    '-o',
  ], maxStdoutBytes: kMaxDesktopClipboardTextBytes);
  if (targetsRes != null && targetsRes.isOk) {
    final targets = utf8
        .decode(targetsRes.stdoutBytes, allowMalformed: true)
        .split('\n')
        .map((s) => s.trim().toLowerCase())
        .toSet();
    for (final mime in _kPreferredImageMimes) {
      if (!targets.contains(mime)) continue;
      final dataRes = await runBoundedClipboardProcess('xclip', [
        '-selection',
        'clipboard',
        '-t',
        mime,
        '-o',
      ], maxStdoutBytes: kMaxDesktopClipboardImageBytes);
      if (dataRes != null && dataRes.isOk && dataRes.stdoutBytes.isNotEmpty) {
        return OsClipboardImage(bytes: dataRes.stdoutBytes, mimeType: mime);
      }
    }
  }
  return null;
}

Future<OsClipboardImage?> _readMacOsClipboardImage() async {
  final pngPaste = await runBoundedClipboardProcess('pngpaste', const [
    '-',
  ], maxStdoutBytes: kMaxDesktopClipboardImageBytes);
  if (pngPaste != null && pngPaste.isOk && pngPaste.stdoutBytes.isNotEmpty) {
    return OsClipboardImage(bytes: pngPaste.stdoutBytes, mimeType: 'image/png');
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
    final res = await runBoundedClipboardProcess('osascript', [
      '-e',
      script,
    ], maxStdoutBytes: kMaxDesktopClipboardTextBytes);
    if (res != null && res.isOk && await tmpFile.exists()) {
      final length = await tmpFile.length();
      if (length > 0 && length <= kMaxDesktopClipboardImageBytes) {
        final bytes = await tmpFile.readAsBytes();
        if (bytes.isNotEmpty) {
          return OsClipboardImage(bytes: bytes, mimeType: 'image/png');
        }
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
  final res = await runBoundedClipboardProcess('powershell', const [
    '-NoProfile',
    '-NonInteractive',
    '-STA',
    '-Command',
    script,
  ], maxStdoutBytes: kMaxDesktopClipboardBase64Bytes);
  if (res != null && res.isOk) {
    final encoded = utf8.decode(res.stdoutBytes, allowMalformed: true).trim();
    if (encoded.isNotEmpty) {
      try {
        final bytes = base64Decode(encoded);
        if (bytes.isNotEmpty &&
            bytes.length <= kMaxDesktopClipboardImageBytes) {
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
