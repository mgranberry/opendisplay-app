import 'package:flutter/foundation.dart';

/// Availability status of a retained gallery asset (`OD-150`).
enum AssetAvailability {
  available,
  missing,
  expired,
  revoked,
}

/// Outcome of loading bytes for a retained gallery asset.
@immutable
class AssetLoadResult {
  const AssetLoadResult._({
    required this.assetId,
    required this.availability,
    this.bytes,
    this.reason,
  });

  factory AssetLoadResult.available({
    required String assetId,
    required Uint8List bytes,
  }) => AssetLoadResult._(
    assetId: assetId,
    availability: AssetAvailability.available,
    bytes: bytes,
  );

  factory AssetLoadResult.unavailable({
    required String assetId,
    required AssetAvailability availability,
    required String reason,
  }) {
    assert(availability != AssetAvailability.available);
    return AssetLoadResult._(
      assetId: assetId,
      availability: availability,
      reason: reason,
    );
  }

  final String assetId;
  final AssetAvailability availability;
  final Uint8List? bytes;
  final String? reason;

  bool get isAvailable =>
      availability == AssetAvailability.available && bytes != null;
}

/// Durable metadata for a retained playlist asset (`OD-150`).
@immutable
class GalleryAssetRecord {
  const GalleryAssetRecord({
    required this.assetId,
    required this.mimeType,
    required this.availability,
    required this.ownerPlaylistIds,
    this.renewableRef,
    this.byteLength = 0,
    this.unavailableReason,
  });

  final String assetId;
  final String mimeType;
  final AssetAvailability availability;
  final Set<String> ownerPlaylistIds;
  final String? renewableRef;
  final int byteLength;
  final String? unavailableReason;

  bool get isReferenced => ownerPlaylistIds.isNotEmpty;
}

/// Portable contract for resolving retained gallery assets (`OD-150`).
abstract class GalleryAssetStore {
  GalleryAssetRecord retainBytes({
    required String assetId,
    required Uint8List bytes,
    required String playlistId,
    String mimeType = 'image/png',
    String? renewableRef,
  });

  Future<AssetLoadResult> loadAsset(String assetId);
  AssetAvailability availabilityOf(String assetId);
  bool releaseReference({required String assetId, required String playlistId});
  List<String> get retainedAssetIds;
}

/// Pure in-memory [GalleryAssetStore] for portable platforms and deterministic
/// tests (`OD-150`, `OD-52`).
///
/// Tracks per-playlist references so releasing an asset from one playlist never
/// deletes a retained copy still referenced by another playlist.
class InMemoryGalleryAssetStore implements GalleryAssetStore {
  final Map<String, _StoredAsset> _assets = {};

  /// Retains bytes or a renewable reference under a durable [assetId] for
  /// [playlistId].
  @override
  GalleryAssetRecord retainBytes({
    required String assetId,
    required Uint8List bytes,
    required String playlistId,
    String mimeType = 'image/png',
    String? renewableRef,
  }) {
    final existing = _assets[assetId];
    if (existing != null) {
      existing.ownerPlaylistIds.add(playlistId);
      existing.bytes = Uint8List.fromList(bytes);
      existing.availability = AssetAvailability.available;
      existing.unavailableReason = null;
      existing.renewableRef = renewableRef ?? existing.renewableRef;
      return existing.toRecord();
    }
    final stored = _StoredAsset(
      assetId: assetId,
      mimeType: mimeType,
      bytes: Uint8List.fromList(bytes),
      availability: AssetAvailability.available,
      ownerPlaylistIds: {playlistId},
      renewableRef: renewableRef,
    );
    _assets[assetId] = stored;
    return stored.toRecord();
  }

  /// Adds an additional playlist reference to an existing asset.
  bool addReference({required String assetId, required String playlistId}) {
    final stored = _assets[assetId];
    if (stored == null) return false;
    stored.ownerPlaylistIds.add(playlistId);
    return true;
  }

  /// Releases [playlistId]'s reference to [assetId].
  ///
  /// Returns `true` if the retained bytes were purged because no playlist
  /// references remain, or `false` if another playlist still retains it (or the
  /// asset did not exist).
  @override
  bool releaseReference({required String assetId, required String playlistId}) {
    final stored = _assets[assetId];
    if (stored == null) return false;
    stored.ownerPlaylistIds.remove(playlistId);
    if (stored.ownerPlaylistIds.isEmpty) {
      _assets.remove(assetId);
      return true;
    }
    return false;
  }

  @override
  List<String> get retainedAssetIds => List.unmodifiable(_assets.keys);

  /// Marks an asset as revoked, expired, or missing while keeping other assets
  /// intact.
  void markUnavailable(
    String assetId, {
    required AssetAvailability availability,
    String? reason,
  }) {
    assert(availability != AssetAvailability.available);
    final stored = _assets[assetId];
    if (stored == null) {
      _assets[assetId] = _StoredAsset(
        assetId: assetId,
        mimeType: 'application/octet-stream',
        bytes: null,
        availability: availability,
        ownerPlaylistIds: <String>{},
        unavailableReason: reason ?? 'Asset $assetId is ${availability.name}',
      );
      return;
    }
    stored.bytes = null;
    stored.availability = availability;
    stored.unavailableReason =
        reason ?? 'Asset $assetId is ${availability.name}';
  }

  GalleryAssetRecord? recordOf(String assetId) => _assets[assetId]?.toRecord();

  @override
  AssetAvailability availabilityOf(String assetId) =>
      _assets[assetId]?.availability ?? AssetAvailability.missing;

  @override
  Future<AssetLoadResult> loadAsset(String assetId) async {
    final stored = _assets[assetId];
    if (stored == null) {
      return AssetLoadResult.unavailable(
        assetId: assetId,
        availability: AssetAvailability.missing,
        reason: 'Asset "$assetId" not found in gallery store',
      );
    }
    if (stored.availability != AssetAvailability.available ||
        stored.bytes == null) {
      return AssetLoadResult.unavailable(
        assetId: assetId,
        availability: stored.availability == AssetAvailability.available
            ? AssetAvailability.missing
            : stored.availability,
        reason:
            stored.unavailableReason ??
            'Asset "$assetId" is ${stored.availability.name}',
      );
    }
    return AssetLoadResult.available(assetId: assetId, bytes: stored.bytes!);
  }
}

class _StoredAsset {
  _StoredAsset({
    required this.assetId,
    required this.mimeType,
    required this.bytes,
    required this.availability,
    required this.ownerPlaylistIds,
    this.renewableRef,
    this.unavailableReason,
  });

  final String assetId;
  final String mimeType;
  Uint8List? bytes;
  AssetAvailability availability;
  final Set<String> ownerPlaylistIds;
  String? renewableRef;
  String? unavailableReason;

  GalleryAssetRecord toRecord() => GalleryAssetRecord(
    assetId: assetId,
    mimeType: mimeType,
    availability: availability,
    ownerPlaylistIds: Set.unmodifiable(ownerPlaylistIds),
    renewableRef: renewableRef,
    byteLength: bytes?.length ?? 0,
    unavailableReason: unavailableReason,
  );
}
