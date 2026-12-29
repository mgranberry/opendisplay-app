import 'web_image_intake_driver.dart';

class _StubWebImagePickerBridge implements WebImagePickerBridge {
  @override
  Future<List<WebPickedImageFile>> pickImageFiles({
    required bool allowMultiple,
    required int maxItems,
  }) async => const [];

  @override
  Stream<List<WebPickedImageFile>> get droppedOrPastedImages =>
      const Stream.empty();

  @override
  void dispose() {}
}

WebImagePickerBridge createWebImagePickerBridge() =>
    _StubWebImagePickerBridge();
