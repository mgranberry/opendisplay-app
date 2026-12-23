import 'dart:convert';
import 'dart:io';

import 'package:flutter/foundation.dart';

import 'gallery_asset_store.dart';

/// Durable file-backed [GalleryAssetStore] that persists retained playlist photo
/// bytes under `<directoryPath>/<safeId>.bin` and metadata in `index.json`.
///
/// Replaces `InMemoryGalleryAssetStore` in production so playlist photos survive
/// app restarts cleanly.
class FileGalleryAssetStore implements GalleryAssetStore {
  FileGalleryAssetStore({required this.directoryPath}) {
    _loadIndexSync();
  }

  final String directoryPath;
  final Map<String, _FileAssetMeta> _index = {};

  String get _indexPath => '$directoryPath/index.json';

  static String _safeFileName(String assetId) {
    final cleaned = assetId.replaceAll(RegExp(r'[^a-zA-Z0-9._-]'), '_');
    return cleaned.isEmpty ? 'asset' : cleaned;
  }

  String _blobPathFor(String assetId) =>
      '$directoryPath/${_safeFileName(assetId)}.bin';

  void _loadIndexSync() {
    try {
      final file = File(_indexPath);
      if (!file.existsSync()) return;
      final raw = jsonDecode(file.readAsStringSync());
      if (raw is! Map<String, dynamic>) return;
      final assets = raw['assets'];
      if (assets is! List) return;
      for (final item in assets) {
        if (item is! Map<String, dynamic>) continue;
        final id = item['assetId'] as String?;
        if (id == null || id.isEmpty) continue;
        final availName = item['availability'] as String? ?? 'available';
        final availability = AssetAvailability.values.firstWhere(
          (a) => a.name == availName,
          orElse: () => AssetAvailability.missing,
        );
        final owners = (item['ownerPlaylistIds'] as List? ?? const [])
            .whereType<String>()
            .toSet();
        _index[id] = _FileAssetMeta(
          assetId: id,
          mimeType: item['mimeType'] as String? ?? 'image/png',
          availability: availability,
          ownerPlaylistIds: owners,
          renewableRef: item['renewableRef'] as String?,
          byteLength: (item['byteLength'] as num?)?.toInt() ?? 0,
          unavailableReason: item['unavailableReason'] as String?,
        );
      }
    } catch (_) {
      // Corrupt or unreadable index starts clean without crashing boot.
    }
  }

  void _persistIndexSync() {
    try {
      final dir = Directory(directoryPath);
      if (!dir.existsSync()) {
        dir.createSync(recursive: true);
      }
      final payload = jsonEncode({
        'version': 1,
        'assets': [
          for (final meta in _index.values)
            {
              'assetId': meta.assetId,
              'mimeType': meta.mimeType,
              'availability': meta.availability.name,
              'ownerPlaylistIds': meta.ownerPlaylistIds.toList(),
              if (meta.renewableRef != null) 'renewableRef': meta.renewableRef,
              'byteLength': meta.byteLength,
              if (meta.unavailableReason != null)
                'unavailableReason': meta.unavailableReason,
            },
        ],
      });
      final tmp = File('$_indexPath.tmp');
      tmp.writeAsStringSync(payload, flush: true);
      tmp.renameSync(_indexPath);
    } catch (_) {
      // Non-fatal if storage is temporarily unavailable.
    }
  }

  /// Retains photo bytes durably on disk for [playlistId].
  GalleryAssetRecord retainBytes({
    required String assetId,
    required Uint8List bytes,
    required String playlistId,
    String mimeType = 'image/png',
    String? renewableRef,
  }) {
    final dir = Directory(directoryPath);
    if (!dir.existsSync()) {
      dir.createSync(recursive: true);
    }
    final blobPath = _blobPathFor(assetId);
    final tmpBlob = File('$blobPath.tmp');
    tmpBlob.writeAsBytesSync(bytes, flush: true);
    tmpBlob.renameSync(blobPath);

    final existing = _index[assetId];
    if (existing != null) {
      existing.ownerPlaylistIds.add(playlistId);
      existing.mimeType = mimeType;
      existing.availability = AssetAvailability.available;
      existing.unavailableReason = null;
      existing.byteLength = bytes.length;
      existing.renewableRef = renewableRef ?? existing.renewableRef;
    } else {
      _index[assetId] = _FileAssetMeta(
        assetId: assetId,
        mimeType: mimeType,
        availability: AssetAvailability.available,
        ownerPlaylistIds: {playlistId},
        renewableRef: renewableRef,
        byteLength: bytes.length,
      );
    }
    _persistIndexSync();
    return _index[assetId]!.toRecord();
  }

  /// Releases [playlistId]'s reference to [assetId], deleting the on-disk blob
  /// once no playlist references remain.
  bool releaseReference({required String assetId, required String playlistId}) {
    final existing = _index[assetId];
    if (existing == null) return false;
    existing.ownerPlaylistIds.remove(playlistId);
    if (existing.ownerPlaylistIds.isEmpty) {
      _index.remove(assetId);
      try {
        final blob = File(_blobPathFor(assetId));
        if (blob.existsSync()) blob.deleteSync();
      } catch (_) {}
      _persistIndexSync();
      return true;
    }
    _persistIndexSync();
    return false;
  }

  GalleryAssetRecord? recordOf(String assetId) => _index[assetId]?.toRecord();

  List<String> get retainedAssetIds => List.unmodifiable(_index.keys);

  @override
  AssetAvailability availabilityOf(String assetId) {
    final meta = _index[assetId];
    if (meta == null) return AssetAvailability.missing;
    if (meta.availability == AssetAvailability.available &&
        !File(_blobPathFor(assetId)).existsSync()) {
      return AssetAvailability.missing;
    }
    return meta.availability;
  }

  @override
  Future<AssetLoadResult> loadAsset(String assetId) async {
    final meta = _index[assetId];
    if (meta == null) {
      return AssetLoadResult.unavailable(
        assetId: assetId,
        availability: AssetAvailability.missing,
        reason: 'Asset "$assetId" not found in gallery store',
      );
    }
    if (meta.availability != AssetAvailability.available) {
      return AssetLoadResult.unavailable(
        assetId: assetId,
        availability: meta.availability,
        reason:
            meta.unavailableReason ??
            'Asset "$assetId" is ${meta.availability.name}',
      );
    }
    final blob = File(_blobPathFor(assetId));
    if (!await blob.exists()) {
      return AssetLoadResult.unavailable(
        assetId: assetId,
        availability: AssetAvailability.missing,
        reason: 'Persisted file missing for asset "$assetId"',
      );
    }
    final bytes = await blob.readAsBytes();
    return AssetLoadResult.available(assetId: assetId, bytes: bytes);
  }
}

class _FileAssetMeta {
  _FileAssetMeta({
    required this.assetId,
    required this.mimeType,
    required this.availability,
    required this.ownerPlaylistIds,
    this.renewableRef,
    this.byteLength = 0,
    this.unavailableReason,
  });

  final String assetId;
  String mimeType;
  AssetAvailability availability;
  final Set<String> ownerPlaylistIds;
  String? renewableRef;
  int byteLength;
  String? unavailableReason;

  GalleryAssetRecord toRecord() => GalleryAssetRecord(
    assetId: assetId,
    mimeType: mimeType,
    availability: availability,
    ownerPlaylistIds: Set.unmodifiable(ownerPlaylistIds),
    renewableRef: renewableRef,
    byteLength: byteLength,
    unavailableReason: unavailableReason,
  );
}
