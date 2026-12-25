import 'dart:typed_data';

bool localFileExistsSync(String path) => false;

Future<bool> localFileExists(String path) async => false;

String? readLocalFileStringSync(String path) => null;

Future<Uint8List> readLocalFileBytes(String path) async {
  throw UnsupportedError('Local filesystem access is unsupported on Web');
}

void writeLocalFileStringAtomicSync(String path, String contents) {
  throw UnsupportedError('Local filesystem access is unsupported on Web');
}

void writeLocalFileBytesAtomicSync(String path, Uint8List bytes) {
  throw UnsupportedError('Local filesystem access is unsupported on Web');
}

void deleteLocalFileIfExistsSync(String path) {}

String resolveDefaultStudioDataDirSync() => 'opendisplay_studio';
