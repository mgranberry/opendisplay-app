import 'dart:io';
import 'dart:typed_data';

bool localFileExistsSync(String path) => File(path).existsSync();

Future<bool> localFileExists(String path) => File(path).exists();

String? readLocalFileStringSync(String path) {
  final file = File(path);
  if (!file.existsSync()) return null;
  return file.readAsStringSync();
}

Future<Uint8List> readLocalFileBytes(String path) => File(path).readAsBytes();

void writeLocalFileStringAtomicSync(String path, String contents) {
  final file = File(path);
  file.parent.createSync(recursive: true);
  final tmp = File('$path.tmp');
  tmp.writeAsStringSync(contents, flush: true);
  tmp.renameSync(path);
}

void writeLocalFileBytesAtomicSync(String path, Uint8List bytes) {
  final file = File(path);
  file.parent.createSync(recursive: true);
  final tmp = File('$path.tmp');
  tmp.writeAsBytesSync(bytes, flush: true);
  tmp.renameSync(path);
}

void deleteLocalFileIfExistsSync(String path) {
  final file = File(path);
  if (file.existsSync()) {
    file.deleteSync();
  }
}

String resolveDefaultStudioDataDirSync() {
  final xdg = Platform.environment['XDG_DATA_HOME'];
  if (xdg != null && xdg.isNotEmpty) {
    return '$xdg/opendisplay_studio';
  }
  final home = Platform.environment['HOME'];
  if (Platform.isIOS || Platform.isMacOS) {
    // On iOS, $HOME is the read-only sandbox container root; Library/Application Support
    // (or Documents) inside the sandbox is durable and writable.
    if (home != null && home.isNotEmpty) {
      return '$home/Library/Application Support/opendisplay_studio';
    }
  }
  if (Platform.isWindows) {
    final appData =
        Platform.environment['APPDATA'] ??
        Platform.environment['LOCALAPPDATA'] ??
        home;
    if (appData != null && appData.isNotEmpty) {
      return '$appData/opendisplay_studio';
    }
  }
  if (home != null && home.isNotEmpty) {
    return '$home/.local/share/opendisplay_studio';
  }
  return '${Directory.systemTemp.path}/opendisplay_studio';
}
