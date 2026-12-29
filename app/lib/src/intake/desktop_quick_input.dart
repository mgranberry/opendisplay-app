// ignore_for_file: prefer_initializing_formals
import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import 'desktop_quick_input_stub.dart'
    if (dart.library.io) 'desktop_quick_input_io.dart'
    as io;
import 'image_intake.dart';

export 'desktop_quick_input_stub.dart'
    if (dart.library.io) 'desktop_quick_input_io.dart'
    show LocalFileStatSnapshot, OsClipboardImage;

const Set<String> _kSupportedImageExtensions = {
  '.png',
  '.jpg',
  '.jpeg',
  '.webp',
  '.gif',
  '.bmp',
};

/// Returns `true` when [nameOrPath] ends with a Studio-supported image suffix.
bool isSupportedImageFilename(String nameOrPath) {
  final lower = nameOrPath.trim().toLowerCase();
  for (final ext in _kSupportedImageExtensions) {
    if (lower.endsWith(ext)) return true;
  }
  return false;
}

/// Checks image magic bytes so partial/truncated writes or non-image payloads
/// are rejected before dithering or uploading (`OD-44`).
bool hasSupportedImageMagic(Uint8List bytes) {
  if (bytes.length < 4) return false;
  // PNG: 89 50 4E 47 0D 0A 1A 0A
  if (bytes.length >= 8 &&
      bytes[0] == 0x89 &&
      bytes[1] == 0x50 &&
      bytes[2] == 0x4E &&
      bytes[3] == 0x47 &&
      bytes[4] == 0x0D &&
      bytes[5] == 0x0A &&
      bytes[6] == 0x1A &&
      bytes[7] == 0x0A) {
    return true;
  }
  // JPEG: FF D8 FF
  if (bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF) {
    return true;
  }
  // GIF87a / GIF89a
  if (bytes.length >= 6 &&
      bytes[0] == 0x47 &&
      bytes[1] == 0x49 &&
      bytes[2] == 0x46 &&
      bytes[3] == 0x38 &&
      (bytes[4] == 0x37 || bytes[4] == 0x39) &&
      bytes[5] == 0x61) {
    return true;
  }
  // WebP: RIFF....WEBP
  if (bytes.length >= 12 &&
      bytes[0] == 0x52 &&
      bytes[1] == 0x49 &&
      bytes[2] == 0x46 &&
      bytes[3] == 0x46 &&
      bytes[8] == 0x57 &&
      bytes[9] == 0x45 &&
      bytes[10] == 0x42 &&
      bytes[11] == 0x50) {
    return true;
  }
  // BMP: 42 4D
  if (bytes[0] == 0x42 && bytes[1] == 0x4D) {
    return true;
  }
  return false;
}

/// Deterministic content fingerprint (length + 64-bit FNV-1a) used to prevent
/// duplicate sends across clipboard pastes, tray drops, and watched folders.
String computeQuickInputFingerprint(Uint8List bytes) {
  var hash = BigInt.parse('0xcbf29ce484222325');
  final prime = BigInt.parse('0x100000001b3');
  final mask64 = BigInt.parse('0xffffffffffffffff');
  for (var i = 0; i < bytes.length; i++) {
    hash = ((hash ^ BigInt.from(bytes[i])) * prime) & mask64;
  }
  return '${bytes.length}:${hash.toRadixString(16).padLeft(16, '0')}';
}

/// Parsed desktop CLI startup arguments (`opendisplay_studio [file...] [--watch-dir <dir>]`).
@immutable
class DesktopStartupArgs {
  const DesktopStartupArgs({this.filePaths = const [], this.watchedFolderPath});

  final List<String> filePaths;
  final String? watchedFolderPath;

  bool get hasQuickInputs => filePaths.isNotEmpty || watchedFolderPath != null;
}

/// Parses desktop CLI arguments into initial image file paths and an optional
/// watched-folder directory.
DesktopStartupArgs parseDesktopStartupArgs(List<String> args) {
  final files = <String>[];
  String? watchDir;

  for (var i = 0; i < args.length; i++) {
    final arg = args[i].trim();
    if (arg.isEmpty) continue;
    if (arg == '--watch-dir' && i + 1 < args.length) {
      final next = args[++i].trim();
      if (next.isNotEmpty) watchDir = next;
      continue;
    }
    if (arg.startsWith('--watch-dir=')) {
      final next = arg.substring('--watch-dir='.length).trim();
      if (next.isNotEmpty) watchDir = next;
      continue;
    }
    if (arg.startsWith('-')) continue;
    files.add(arg);
  }
  return DesktopStartupArgs(
    filePaths: List.unmodifiable(files),
    watchedFolderPath: watchDir,
  );
}

/// Outcome of a desktop quick-input operation (paste, tray drop, or CLI arg).
sealed class DesktopQuickInputResult {
  const DesktopQuickInputResult();
}

final class DesktopQuickInputLoaded extends DesktopQuickInputResult {
  const DesktopQuickInputLoaded({
    required this.acceptedCount,
    required this.fingerprint,
    required this.sourceLabel,
    this.report,
  });

  final int acceptedCount;
  final String fingerprint;
  final String sourceLabel;
  final IntakeBatchReport? report;
}

final class DesktopQuickInputDuplicateSkipped extends DesktopQuickInputResult {
  const DesktopQuickInputDuplicateSkipped({
    required this.fingerprint,
    required this.sourceLabel,
  });

  final String fingerprint;
  final String sourceLabel;
}

final class DesktopQuickInputEmpty extends DesktopQuickInputResult {
  const DesktopQuickInputEmpty({required this.message});

  final String message;
}

final class DesktopQuickInputRejected extends DesktopQuickInputResult {
  const DesktopQuickInputRejected({required this.report});

  final IntakeBatchReport report;
}

/// Raw image payload obtained from the desktop clipboard.
@immutable
class DesktopClipboardPayload {
  const DesktopClipboardPayload({
    required this.bytes,
    required this.mimeType,
    required this.name,
  });

  final Uint8List bytes;
  final String mimeType;
  final String name;
}

/// Abstract desktop clipboard image reader so `Ctrl+V` / `Cmd+V` quick input
/// can be deterministically unit-tested without an OS clipboard daemon.
abstract class DesktopClipboardImageReader {
  Future<DesktopClipboardPayload?> readImage();
}

/// Abstract local file reader used by [DesktopImageIntakeDriver] and
/// [DesktopWatchedFolderController] so tests never depend on platform quirks.
abstract class DesktopQuickInputFs {
  Future<io.LocalFileStatSnapshot> stat(String path);
  Future<Uint8List> readBytes(String path);
  String? resolveImagePathFromText(String raw);
  Future<List<String>> listDirectoryImagePaths(String dirPath);
  Stream<String> watchDirectoryPaths(String dirPath);
}

/// Production filesystem adapter backed by `dart:io` on Desktop and a Web-safe
/// no-op stub on Web.
class SystemDesktopQuickInputFs implements DesktopQuickInputFs {
  const SystemDesktopQuickInputFs();

  @override
  Future<io.LocalFileStatSnapshot> stat(String path) => io.statLocalFile(path);

  @override
  Future<Uint8List> readBytes(String path) =>
      io.readDesktopLocalFileBytes(path);

  @override
  String? resolveImagePathFromText(String raw) =>
      io.resolveLocalImagePathFromText(raw);

  @override
  Future<List<String>> listDirectoryImagePaths(String dirPath) =>
      io.listLocalDirectoryImagePaths(dirPath);

  @override
  Stream<String> watchDirectoryPaths(String dirPath) =>
      io.watchLocalDirectoryPaths(dirPath);
}

/// Production desktop clipboard reader: tries OS-native clipboard image bytes
/// first (`wl-paste` / `xclip` / `pngpaste` / `osascript` / PowerShell), then
/// falls back to `Clipboard.getData(Clipboard.kTextPlain)` for copied image
/// file paths or `file://` URIs.
class SystemDesktopClipboardImageReader implements DesktopClipboardImageReader {
  SystemDesktopClipboardImageReader({
    DesktopQuickInputFs fs = const SystemDesktopQuickInputFs(),
    Future<io.OsClipboardImage?> Function()? readOsImage,
    Future<String?> Function()? readClipboardText,
  }) : _fs = fs,
       _readOsImage = readOsImage ?? io.readOsClipboardImageBytes,
       _readClipboardText = readClipboardText ?? _defaultReadClipboardText;

  static Future<String?> _defaultReadClipboardText() async {
    try {
      final data = await Clipboard.getData(Clipboard.kTextPlain);
      return data?.text;
    } catch (_) {
      return null;
    }
  }

  final DesktopQuickInputFs _fs;
  final Future<io.OsClipboardImage?> Function() _readOsImage;
  final Future<String?> Function() _readClipboardText;

  @override
  Future<DesktopClipboardPayload?> readImage() async {
    final osImage = await _readOsImage();
    if (osImage != null && osImage.bytes.isNotEmpty) {
      return DesktopClipboardPayload(
        bytes: osImage.bytes,
        mimeType: osImage.mimeType,
        name: 'clipboard.${_extForMime(osImage.mimeType)}',
      );
    }

    final text = await _readClipboardText();
    if (text == null || text.trim().isEmpty) return null;
    for (final line in text.split('\n')) {
      final path = _fs.resolveImagePathFromText(line);
      if (path == null) continue;
      final stat = await _fs.stat(path);
      if (!stat.exists || !stat.isFile || stat.size <= 0) continue;
      final bytes = await _fs.readBytes(path);
      if (bytes.isEmpty) continue;
      final name = _basename(path);
      return DesktopClipboardPayload(
        bytes: bytes,
        mimeType: guessImageMimeFromName(name),
        name: name,
      );
    }
    return null;
  }

  static String _extForMime(String mime) {
    final lower = mime.toLowerCase();
    if (lower.contains('jpeg') || lower.contains('jpg')) return 'jpg';
    if (lower.contains('webp')) return 'webp';
    if (lower.contains('gif')) return 'gif';
    if (lower.contains('bmp')) return 'bmp';
    return 'png';
  }
}

String _basename(String path) {
  final normalized = path.replaceAll('\\', '/');
  final idx = normalized.lastIndexOf('/');
  return idx >= 0 ? normalized.substring(idx + 1) : normalized;
}

/// MethodChannel used by native desktop runners (Linux GTK, macOS, Windows) to
/// deliver OS file drag-and-drop / tray-drop URI lists to Flutter (`OD-44`).
const String kDesktopDropChannelName = 'org.opendisplay.studio/desktop_drop';

/// Single-owner MethodChannel bridge forwarding native OS file drops into
/// `StudioShellController.ingestDroppedPaths`.
class DesktopDropChannelBridge {
  DesktopDropChannelBridge({
    required Future<void> Function(List<String> paths) onFilesDropped,
    MethodChannel? channel,
  }) : _onFilesDropped = onFilesDropped,
       _channel = channel ?? const MethodChannel(kDesktopDropChannelName);

  final Future<void> Function(List<String> paths) _onFilesDropped;
  final MethodChannel _channel;
  bool _started = false;
  bool _disposed = false;

  void start() {
    if (_disposed || _started) return;
    _started = true;
    _channel.setMethodCallHandler(_handleMethodCall);
  }

  Future<Object?> _handleMethodCall(MethodCall call) async {
    if (_disposed || call.method != 'onFilesDropped') return null;
    final args = call.arguments;
    if (args is! List<Object?>) return null;
    final paths = args
        .whereType<String>()
        .where((s) => s.trim().isNotEmpty)
        .toList(growable: false);
    if (paths.isEmpty) return null;
    await _onFilesDropped(paths);
    return true;
  }

  void dispose() {
    if (_disposed) return;
    _disposed = true;
    if (_started) {
      _channel.setMethodCallHandler(null);
      _started = false;
    }
  }
}

/// Desktop [FileSelectorImageIntakeDriver] combining native `file_selector`
/// picking with CLI file arguments, drag-and-drop / tray-drop paths, and
/// `Ctrl+V`/`Cmd+V` clipboard image paste (`OD-44`).
class DesktopImageIntakeDriver extends FileSelectorImageIntakeDriver {
  DesktopImageIntakeDriver({
    ImageIntakeDriver? pickerDriver,
    DesktopClipboardImageReader? clipboardReader,
    DesktopQuickInputFs fs = const SystemDesktopQuickInputFs(),
    List<String> initialFilePaths = const [],
    super.clock,
    super.maxFileBytes = kMaxIntakeFileBytes,
    super.maxBatchBytes = kMaxIntakeBatchBytes,
  }) : _pickerOverride = pickerDriver,
       _clipboardReader =
           clipboardReader ?? SystemDesktopClipboardImageReader(fs: fs),
       _fs = fs,
       _initialFilePaths = List.unmodifiable(initialFilePaths),
       _clock = clock ?? DateTime.now;

  final ImageIntakeDriver? _pickerOverride;
  final DesktopClipboardImageReader _clipboardReader;
  final DesktopQuickInputFs _fs;
  final List<String> _initialFilePaths;
  final DateTime Function() _clock;

  final StreamController<ImageIntakeBatch> _incomingCtrl =
      StreamController<ImageIntakeBatch>.broadcast();
  bool _initialConsumed = false;
  bool _disposed = false;
  int _batchSeq = 0;
  String? _lastAcceptedFingerprint;
  String? _lastAcceptedDedupKey;

  /// Most recently accepted quick-input content fingerprint (used for
  /// duplicate-send suppression across repeated pastes/drops).
  String? get lastAcceptedFingerprint => _lastAcceptedFingerprint;

  /// Clears the duplicate-suppression fingerprint (e.g. when the user switches
  /// target display, clears intake, or picks another image).
  void clearDuplicateGuard() {
    _lastAcceptedFingerprint = null;
    _lastAcceptedDedupKey = null;
  }

  static String _dedupKey(String? targetKey, String fingerprint) =>
      '${targetKey ?? ""}::$fingerprint';

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => _incomingCtrl.stream;

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async {
    if (_disposed || _initialConsumed || _initialFilePaths.isEmpty) return null;
    _initialConsumed = true;
    final built = await _buildBatchFromPaths(
      _initialFilePaths,
      source: _initialFilePaths.length > 1
          ? ImageIntakeSource.multipleShare
          : ImageIntakeSource.singleShare,
    );
    if (built.firstFingerprint != null) {
      _lastAcceptedFingerprint = built.firstFingerprint;
      _lastAcceptedDedupKey = _dedupKey(null, built.firstFingerprint!);
    }
    return built.batch;
  }

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    final override = _pickerOverride;
    final batch = override != null
        ? await override.pickVisualMedia(
            allowMultiple: allowMultiple,
            maxItems: maxItems,
            retention: retention,
          )
        : await super.pickVisualMedia(
            allowMultiple: allowMultiple,
            maxItems: maxItems,
            retention: retention,
          );
    if (batch != null && batch.items.any((i) => i.isOk)) {
      // A new file-picker selection supersedes the previous quick-input item so
      // re-pasting or re-dropping an earlier image is never falsely suppressed.
      clearDuplicateGuard();
    }
    return batch;
  }

  @override
  Future<void> clearTransientIntakeCache() {
    clearDuplicateGuard();
    return _pickerOverride?.clearTransientIntakeCache() ??
        super.clearTransientIntakeCache();
  }

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async {
    if (item.inlineBytes != null) return item.inlineBytes!;
    final override = _pickerOverride;
    if (override != null) return override.readItemBytes(item);
    return super.readItemBytes(item);
  }

  /// Ingests one or more dropped file paths or `file://` URIs (e.g. from a
  /// desktop drag-and-drop event or system-tray drop) into [incomingShareStream].
  Future<DesktopQuickInputResult> ingestDroppedPaths(
    List<String> rawPaths, {
    String? targetKey,
    bool deduplicate = true,
  }) async {
    if (_disposed || rawPaths.isEmpty) {
      return const DesktopQuickInputEmpty(message: 'No dropped files found');
    }
    final built = await _buildBatchFromPaths(
      rawPaths,
      source: rawPaths.length > 1
          ? ImageIntakeSource.multipleShare
          : ImageIntakeSource.singleShare,
    );
    final report = built.batch.report!;
    if (report.acceptedCount == 0) {
      return DesktopQuickInputRejected(report: report);
    }
    final fp = built.firstFingerprint!;
    final key = _dedupKey(targetKey, fp);
    if (deduplicate && key == _lastAcceptedDedupKey) {
      return DesktopQuickInputDuplicateSkipped(
        fingerprint: fp,
        sourceLabel: 'drop',
      );
    }
    _lastAcceptedFingerprint = fp;
    _lastAcceptedDedupKey = key;
    if (!_disposed) {
      _incomingCtrl.add(built.batch);
    }
    return DesktopQuickInputLoaded(
      acceptedCount: report.acceptedCount,
      fingerprint: fp,
      sourceLabel: 'drop',
      report: report,
    );
  }

  /// Reads an image (or copied image file path) from the OS clipboard and emits
  /// it on [incomingShareStream].
  Future<DesktopQuickInputResult> pasteFromClipboard({
    String? targetKey,
    bool deduplicate = true,
  }) async {
    if (_disposed) {
      return const DesktopQuickInputEmpty(message: 'Intake closed');
    }
    final payload = await _clipboardReader.readImage();
    if (payload == null) {
      return const DesktopQuickInputEmpty(
        message: 'Clipboard does not contain an image',
      );
    }
    final name = payload.name.isEmpty ? 'clipboard.png' : payload.name;
    if (payload.bytes.isEmpty) {
      return DesktopQuickInputRejected(
        report: IntakeBatchReport(
          acceptedCount: 0,
          rejectedFiles: [
            IntakeRejectedFile(
              name: name,
              reasonCode: 'empty_file',
              message: 'Clipboard image is empty',
              byteSize: 0,
            ),
          ],
        ),
      );
    }
    if (payload.bytes.length > maxFileBytes) {
      return DesktopQuickInputRejected(
        report: IntakeBatchReport(
          acceptedCount: 0,
          rejectedFiles: [
            IntakeRejectedFile(
              name: name,
              reasonCode: 'file_too_large',
              message:
                  'Clipboard image exceeds ${(maxFileBytes / (1024 * 1024)).round()} MB limit',
              byteSize: payload.bytes.length,
            ),
          ],
        ),
      );
    }
    if (!hasSupportedImageMagic(payload.bytes)) {
      return DesktopQuickInputRejected(
        report: IntakeBatchReport(
          acceptedCount: 0,
          rejectedFiles: [
            IntakeRejectedFile(
              name: name,
              reasonCode: 'unsupported_image_data',
              message: 'Clipboard data is not a supported image format',
              byteSize: payload.bytes.length,
            ),
          ],
        ),
      );
    }

    final fp = computeQuickInputFingerprint(payload.bytes);
    final key = _dedupKey(targetKey, fp);
    if (deduplicate && key == _lastAcceptedDedupKey) {
      return DesktopQuickInputDuplicateSkipped(
        fingerprint: fp,
        sourceLabel: 'clipboard',
      );
    }
    _lastAcceptedFingerprint = fp;
    _lastAcceptedDedupKey = key;

    final stamp = _clock().millisecondsSinceEpoch;
    final seq = ++_batchSeq;
    const report = IntakeBatchReport(acceptedCount: 1);
    final batch = ImageIntakeBatch(
      source: ImageIntakeSource.singleShare,
      retention: ImageRetentionMode.transient,
      report: report,
      items: [
        IntakeItem(
          id: 'desktop_clip_${stamp}_$seq',
          orderIndex: 0,
          source: ImageIntakeSource.singleShare,
          retention: ImageRetentionMode.transient,
          mimeType: payload.mimeType,
          byteLength: payload.bytes.length,
          inlineBytes: payload.bytes,
        ),
      ],
    );
    if (!_disposed) {
      _incomingCtrl.add(batch);
    }
    return DesktopQuickInputLoaded(
      acceptedCount: 1,
      fingerprint: fp,
      sourceLabel: 'clipboard',
      report: report,
    );
  }

  Future<({ImageIntakeBatch batch, String? firstFingerprint})>
  _buildBatchFromPaths(
    List<String> rawPaths, {
    required ImageIntakeSource source,
  }) async {
    final stamp = _clock().millisecondsSinceEpoch;
    final seq = ++_batchSeq;
    final items = <IntakeItem>[];
    final rejected = <IntakeRejectedFile>[];
    var batchBytes = 0;
    var acceptedCount = 0;
    String? firstFingerprint;

    for (var i = 0; i < rawPaths.length; i++) {
      final raw = rawPaths[i].trim();
      final resolved = _fs.resolveImagePathFromText(raw) ?? raw;
      final name = _basename(resolved.isNotEmpty ? resolved : 'drop_$i');
      if (!isSupportedImageFilename(resolved)) {
        const msg = 'Unsupported file type (expected image)';
        rejected.add(
          IntakeRejectedFile(
            name: name,
            reasonCode: 'unsupported_mime',
            message: msg,
          ),
        );
        items.add(
          IntakeItem(
            id: 'desktop_drop_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: ImageRetentionMode.transient,
            errorCode: 'unsupported_mime',
            errorMessage: msg,
          ),
        );
        continue;
      }

      final stat = await _fs.stat(resolved);
      if (!stat.exists || !stat.isFile) {
        final msg = 'File "$name" not found';
        rejected.add(
          IntakeRejectedFile(name: name, reasonCode: 'not_found', message: msg),
        );
        items.add(
          IntakeItem(
            id: 'desktop_drop_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: ImageRetentionMode.transient,
            errorCode: 'not_found',
            errorMessage: msg,
          ),
        );
        continue;
      }

      if (stat.size <= 0) {
        final msg = 'Selected file "$name" is empty';
        rejected.add(
          IntakeRejectedFile(
            name: name,
            reasonCode: 'empty_file',
            message: msg,
            byteSize: 0,
          ),
        );
        items.add(
          IntakeItem(
            id: 'desktop_drop_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: ImageRetentionMode.transient,
            errorCode: 'empty_file',
            errorMessage: msg,
          ),
        );
        continue;
      }

      if (stat.size > maxFileBytes) {
        final msg =
            'File exceeds ${(maxFileBytes / (1024 * 1024)).round()} MB limit';
        rejected.add(
          IntakeRejectedFile(
            name: name,
            reasonCode: 'file_too_large',
            message: msg,
            byteSize: stat.size,
          ),
        );
        items.add(
          IntakeItem(
            id: 'desktop_drop_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: ImageRetentionMode.transient,
            byteLength: stat.size,
            errorCode: 'file_too_large',
            errorMessage: msg,
          ),
        );
        continue;
      }

      if (batchBytes + stat.size > maxBatchBytes) {
        final msg =
            'Batch exceeds ${(maxBatchBytes / (1024 * 1024)).round()} MB limit';
        rejected.add(
          IntakeRejectedFile(
            name: name,
            reasonCode: 'batch_too_large',
            message: msg,
            byteSize: stat.size,
          ),
        );
        items.add(
          IntakeItem(
            id: 'desktop_drop_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: ImageRetentionMode.transient,
            byteLength: stat.size,
            errorCode: 'batch_too_large',
            errorMessage: msg,
          ),
        );
        continue;
      }

      Uint8List bytes;
      try {
        bytes = await _fs.readBytes(resolved);
      } catch (err) {
        final msg = 'Failed to read file: $err';
        rejected.add(
          IntakeRejectedFile(
            name: name,
            reasonCode: 'read_error',
            message: msg,
          ),
        );
        items.add(
          IntakeItem(
            id: 'desktop_drop_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: ImageRetentionMode.transient,
            errorCode: 'read_error',
            errorMessage: msg,
          ),
        );
        continue;
      }

      if (!hasSupportedImageMagic(bytes)) {
        const msg = 'File header is not a supported image format';
        rejected.add(
          IntakeRejectedFile(
            name: name,
            reasonCode: 'unsupported_image_data',
            message: msg,
            byteSize: bytes.length,
          ),
        );
        items.add(
          IntakeItem(
            id: 'desktop_drop_${stamp}_${seq}_$i',
            orderIndex: i,
            source: source,
            retention: ImageRetentionMode.transient,
            byteLength: bytes.length,
            errorCode: 'unsupported_image_data',
            errorMessage: msg,
          ),
        );
        continue;
      }

      batchBytes += bytes.length;
      acceptedCount++;
      firstFingerprint ??= computeQuickInputFingerprint(bytes);
      items.add(
        IntakeItem(
          id: 'desktop_drop_${stamp}_${seq}_$i',
          orderIndex: i,
          source: source,
          retention: ImageRetentionMode.transient,
          mimeType: guessImageMimeFromName(name),
          cachedPath: resolved,
          byteLength: bytes.length,
          inlineBytes: bytes,
        ),
      );
    }

    return (
      batch: ImageIntakeBatch(
        source: source,
        retention: ImageRetentionMode.transient,
        items: List.unmodifiable(items),
        report: IntakeBatchReport(
          acceptedCount: acceptedCount,
          rejectedFiles: List.unmodifiable(rejected),
        ),
      ),
      firstFingerprint: firstFingerprint,
    );
  }

  void dispose() {
    _disposed = true;
    unawaited(_incomingCtrl.close());
  }
}

/// Factory wired into `StudioPlatformConfig` on Desktop targets (`OD-44`).
DesktopImageIntakeDriver createDesktopImageIntakeDriver({
  List<String> initialFilePaths = const [],
}) => DesktopImageIntakeDriver(initialFilePaths: initialFilePaths);

/// Outcome returned by the watched-folder auto-push callback.
enum DesktopAutoPushOutcome { sent, cancelled, skippedNoTarget, failed }

/// Explicit sealed state for [DesktopWatchedFolderController].
sealed class WatchedFolderState {
  const WatchedFolderState();
}

final class WatchedFolderIdle extends WatchedFolderState {
  const WatchedFolderIdle();
}

final class WatchedFolderActive extends WatchedFolderState {
  const WatchedFolderActive({
    required this.directoryPath,
    this.pushedCount = 0,
    this.duplicateSkips = 0,
    this.partialWriteWaits = 0,
    this.cancelledCount = 0,
  });

  final String directoryPath;
  final int pushedCount;
  final int duplicateSkips;
  final int partialWriteWaits;
  final int cancelledCount;
}

final class WatchedFolderError extends WatchedFolderState {
  const WatchedFolderError(this.message);

  final String message;
}

/// Single-owner desktop watched-folder auto-push controller (`OD-44`).
///
/// Guarantees:
/// - **Partial-write safety**: waits for file `(size, modifiedMs)` to stabilize
///   across [settleDelay] and verifies [hasSupportedImageMagic] before dispatch.
/// - **Duplicate suppression**: tracks `(targetDeviceKey, contentFingerprint)`
///   of successfully sent and in-flight files so repeated OS modify events or
///   identical saves never trigger duplicate uploads.
/// - **Cancellation hygiene**: a cancelled send does not mark the fingerprint
///   as delivered and does not auto-retry in a tight loop; stopping or
///   disposing cancels all pending settle timers and fences stale async work.
class DesktopWatchedFolderController extends ChangeNotifier {
  DesktopWatchedFolderController({
    required Future<DesktopAutoPushOutcome> Function({
      required String path,
      required Uint8List bytes,
      required String mimeType,
      required String fingerprint,
    })
    onDispatchImage,
    required String? Function() resolveTargetDeviceKey,
    DesktopQuickInputFs fs = const SystemDesktopQuickInputFs(),
    this.settleDelay = const Duration(milliseconds: 350),
    this.maxFileBytes = kMaxIntakeFileBytes,
    this.maxStabilityRetries = 4,
  }) : _onDispatchImage = onDispatchImage,
       _resolveTargetDeviceKey = resolveTargetDeviceKey,
       _fs = fs;

  final Future<DesktopAutoPushOutcome> Function({
    required String path,
    required Uint8List bytes,
    required String mimeType,
    required String fingerprint,
  })
  _onDispatchImage;
  final String? Function() _resolveTargetDeviceKey;
  final DesktopQuickInputFs _fs;
  final Duration settleDelay;
  final int maxFileBytes;
  final int maxStabilityRetries;

  WatchedFolderState _state = const WatchedFolderIdle();
  StreamSubscription<String>? _watchSub;
  final Map<String, Timer> _pendingTimers = {};
  final Set<String> _deliveredTargetFingerprints = {};
  final Set<String> _inFlightTargetFingerprints = {};
  int _generation = 0;
  bool _disposed = false;

  WatchedFolderState get state => _state;
  bool get isWatching => _state is WatchedFolderActive;

  Future<void> start(String directoryPath) async {
    if (_disposed) return;
    await stop();
    if (_disposed) return;
    final gen = ++_generation;
    try {
      _watchSub = _fs
          .watchDirectoryPaths(directoryPath)
          .listen(
            (path) => _schedulePathCheck(path, gen, attempt: 0),
            onError: (Object err) {
              if (_disposed || gen != _generation) return;
              _state = WatchedFolderError('Watch error: $err');
              notifyListeners();
            },
          );
      _state = WatchedFolderActive(directoryPath: directoryPath);
      notifyListeners();
    } catch (err) {
      _state = WatchedFolderError('Unable to watch "$directoryPath": $err');
      notifyListeners();
    }
  }

  Future<void> stop() async {
    _generation++;
    for (final timer in _pendingTimers.values) {
      timer.cancel();
    }
    _pendingTimers.clear();
    await _watchSub?.cancel();
    _watchSub = null;
    if (!_disposed && _state is! WatchedFolderIdle) {
      _state = const WatchedFolderIdle();
      notifyListeners();
    }
  }

  /// Clears delivered-fingerprint history (e.g. when the user explicitly wants
  /// to re-push previously sent files).
  void clearDeliveredHistory() {
    _deliveredTargetFingerprints.clear();
  }

  void _schedulePathCheck(
    String path,
    int gen, {
    required int attempt,
    io.LocalFileStatSnapshot? previousStat,
  }) {
    if (_disposed || gen != _generation) return;
    if (!isSupportedImageFilename(path)) return;
    _pendingTimers[path]?.cancel();
    _pendingTimers[path] = Timer(settleDelay, () {
      _pendingTimers.remove(path);
      unawaited(
        _inspectAndMaybeDispatch(
          path,
          gen,
          attempt: attempt,
          previousStat: previousStat,
        ),
      );
    });
  }

  Future<void> _inspectAndMaybeDispatch(
    String path,
    int gen, {
    required int attempt,
    io.LocalFileStatSnapshot? previousStat,
  }) async {
    if (_disposed || gen != _generation) return;
    final stat = await _fs.stat(path);
    if (_disposed || gen != _generation) return;
    if (!stat.exists || !stat.isFile || stat.size > maxFileBytes) return;

    // Partial-write stability gate: require two identical non-empty stat
    // snapshots across `settleDelay`.
    final isGrowingOrEmpty =
        stat.size <= 0 ||
        previousStat == null ||
        previousStat.size != stat.size ||
        previousStat.modifiedMs != stat.modifiedMs;
    if (isGrowingOrEmpty) {
      if (attempt < maxStabilityRetries) {
        _bumpCounters(partialWriteWaits: 1);
        _schedulePathCheck(path, gen, attempt: attempt + 1, previousStat: stat);
      }
      return;
    }

    Uint8List bytes;
    try {
      bytes = await _fs.readBytes(path);
    } catch (_) {
      return;
    }
    if (_disposed || gen != _generation) return;
    if (bytes.length != stat.size || !hasSupportedImageMagic(bytes)) {
      if (attempt < maxStabilityRetries) {
        _bumpCounters(partialWriteWaits: 1);
        _schedulePathCheck(path, gen, attempt: attempt + 1, previousStat: stat);
      }
      return;
    }

    final targetKey = _resolveTargetDeviceKey();
    if (targetKey == null || targetKey.isEmpty) return;
    final fingerprint = computeQuickInputFingerprint(bytes);
    final dedupKey = '$targetKey::$fingerprint';

    if (_deliveredTargetFingerprints.contains(dedupKey) ||
        _inFlightTargetFingerprints.contains(dedupKey)) {
      _bumpCounters(duplicateSkips: 1);
      return;
    }

    _inFlightTargetFingerprints.add(dedupKey);
    try {
      final outcome = await _onDispatchImage(
        path: path,
        bytes: bytes,
        mimeType: guessImageMimeFromName(_basename(path)),
        fingerprint: fingerprint,
      );
      if (_disposed || gen != _generation) return;
      switch (outcome) {
        case DesktopAutoPushOutcome.sent:
          _deliveredTargetFingerprints.add(dedupKey);
          _bumpCounters(pushedCount: 1);
        case DesktopAutoPushOutcome.cancelled:
          _bumpCounters(cancelledCount: 1);
        case DesktopAutoPushOutcome.skippedNoTarget:
        case DesktopAutoPushOutcome.failed:
          break;
      }
    } finally {
      _inFlightTargetFingerprints.remove(dedupKey);
    }
  }

  void _bumpCounters({
    int pushedCount = 0,
    int duplicateSkips = 0,
    int partialWriteWaits = 0,
    int cancelledCount = 0,
  }) {
    final current = _state;
    if (_disposed || current is! WatchedFolderActive) return;
    _state = WatchedFolderActive(
      directoryPath: current.directoryPath,
      pushedCount: current.pushedCount + pushedCount,
      duplicateSkips: current.duplicateSkips + duplicateSkips,
      partialWriteWaits: current.partialWriteWaits + partialWriteWaits,
      cancelledCount: current.cancelledCount + cancelledCount,
    );
    notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    unawaited(stop());
    super.dispose();
  }
}
