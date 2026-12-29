import 'package:file_selector/file_selector.dart' as fs;

import 'web_firmware_picker.dart';

const fs.XTypeGroup _kFirmwareTypeGroup = fs.XTypeGroup(
  label: 'Firmware',
  extensions: ['bin', 'zip'],
  mimeTypes: ['application/octet-stream', 'application/zip'],
);

/// Picks a `.bin` or `.zip` firmware image via official `package:file_selector`
/// (replaces hand-rolled hidden `<input type="file">` DOM boilerplate).
Future<WebPickedFirmwareFile?> pickWebFirmwareFile() async {
  final picked = await fs.openFile(
    acceptedTypeGroups: const [_kFirmwareTypeGroup],
  );
  if (picked == null) return null;
  final name = picked.name.isNotEmpty ? picked.name : 'firmware.bin';
  final bytes = await picked.readAsBytes();
  return WebPickedFirmwareFile(
    name: name,
    bytes: bytes,
    kind: WebPickedFirmwareFile.classifyName(name),
  );
}
