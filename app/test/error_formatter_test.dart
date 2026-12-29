import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/src/widgets/error_formatter.dart';

void main() {
  group('formatStudioError', () {
    test('unwraps AnyhowException and strips Rust stack backtraces', () {
      const raw =
          'AnyhowException(failed to decode PNG header\n\nStack backtrace:\n   0: od_bridge::api::decode\n   1: std::panicking)';
      expect(formatStudioError(raw), 'failed to decode PNG header');
    });

    test('strips StateError / Exception prefixes', () {
      expect(
        formatStudioError(StateError('Device config missing')),
        'Device config missing',
      );
      expect(
        formatStudioError(Exception('Invalid preset name')),
        'Invalid preset name',
      );
    });

    test('maps known transport, timeout, auth, and cancellation errors', () {
      expect(
        formatStudioError('AnyhowException(operation timed out after 15s)'),
        'Connection timed out. Make sure the display is awake and nearby.',
      );
      expect(
        formatStudioError('Exception: user_cancelled'),
        'Operation cancelled.',
      );
      expect(
        formatStudioError('AnyhowException(AUTH_REQUIRED: missing key)'),
        'Display authentication failed. Check the saved device key.',
      );
      expect(
        formatStudioError('SocketException: Connection refused'),
        'Could not reach the display over the network.',
      );
      expect(
        formatStudioError(
          'AnyhowException(UncertainOutcome("disconnected during commit"))',
        ),
        'Display state is uncertain — check the screen before resending.',
      );
    });
  });
}
