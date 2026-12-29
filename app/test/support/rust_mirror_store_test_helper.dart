import 'dart:io';

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';

ExternalLibrary locateTestBridgeLib() {
  for (final path in const [
    '../target/debug/libod_bridge.so',
    'target/debug/libod_bridge.so',
    '../target/release/libod_bridge.so',
    'target/release/libod_bridge.so',
  ]) {
    if (File(path).existsSync()) {
      return ExternalLibrary.open(File(path).absolute.path);
    }
  }
  throw StateError(
    'libod_bridge.so not found in target/debug or target/release',
  );
}

Future<void> ensureTestRustLib() async {
  await ensureRustLibInitialized(externalLibrary: locateTestBridgeLib());
}

/// Real Rust-backed [MirrorRulePersistence] for unit tests so every test exercises
/// the exact production `mirror_store_v1.json` FFI path rather than a legacy
/// in-memory JSON fallback.
class RustTestMirrorRulePersistence extends MirrorRulePersistence {
  RustTestMirrorRulePersistence({
    Directory? dir,
    this.legacyRulesJson,
    this.legacyPolicyJson,
  }) : _ownsDir = dir == null,
       _dir =
           dir ?? Directory.systemTemp.createTempSync('od_mirror_store_test_');

  final bool _ownsDir;
  final Directory _dir;
  String? legacyRulesJson;
  String? legacyPolicyJson;

  String get storePath => '${_dir.path}/mirror_state_v1.json';

  @override
  Future<String?> loadJson() async => legacyRulesJson;

  @override
  Future<void> saveJson(String json) async {
    legacyRulesJson = json;
  }

  @override
  Future<String?> loadPolicyJson() async => legacyPolicyJson;

  @override
  Future<void> savePolicyJson(String json) async {
    legacyPolicyJson = json;
  }

  @override
  Future<String?> getMirrorStatePath() async => storePath;

  @override
  Future<MirrorBootstrapResult> loadBootstrap() async =>
      MirrorBootstrapResult.ready(
        storePath: storePath,
        legacyRulesJson: legacyRulesJson,
        legacyPolicyJson: legacyPolicyJson,
      );

  void dispose() {
    if (_ownsDir && _dir.existsSync()) {
      try {
        _dir.deleteSync(recursive: true);
      } catch (_) {}
    }
  }
}

/// Allocates a temporary Rust-backed [MirrorRuleStore] and registers cleanup.
Future<MirrorRuleStore> createTestRustMirrorStore({
  int Function()? clockMs,
  String? legacyRulesJson,
  String? legacyPolicyJson,
}) async {
  await ensureTestRustLib();
  final persistence = RustTestMirrorRulePersistence(
    legacyRulesJson: legacyRulesJson,
    legacyPolicyJson: legacyPolicyJson,
  );
  addTearDown(persistence.dispose);
  final store = MirrorRuleStore(
    persistence: persistence,
    rustStorePath: persistence.storePath,
    clockMs: clockMs,
  );
  return store;
}
