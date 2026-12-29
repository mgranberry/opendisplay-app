import 'web_indexed_db.dart';

final WebBlobKvStore _stubStore = InMemoryWebBlobKvStore();

WebBlobKvStore getPlatformWebBlobKvStore() => _stubStore;
