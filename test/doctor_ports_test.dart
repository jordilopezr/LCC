// The Doctor's firewall row checks the ports LCC really connects to on a VM:
// 22, 3389, and VNC on the display remembered for that VM. On 2026-10-01 the
// row said the firewall was fine while 5900 was closed — it never looked at a
// port. And the display is only right once the stored map has been read:
// `VncDisplayNotifier.build()` starts empty, so reading `state` too early
// answers 0 — port 5900 — for a VM saved on :1 (see vnc_display_race_test).
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';
import 'package:linux_cloud_connector/src/features/connectivity_doctor.dart';
import 'package:linux_cloud_connector/src/features/settings_provider.dart';
import 'package:linux_cloud_connector/src/features/vnc_display.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  setUp(() => SharedPreferences.setMockInitialValues({
        'vnc_displays': encodeVncDisplays({'p:z:vm-a': 1}),
      }));

  test('the VNC port is the remembered display, even before it is loaded',
      () async {
    final c = ProviderContainer();
    addTearDown(c.dispose);

    c.read(vncDisplayProvider); // first touch: the stored map is not read yet
    final ports =
        await doctorPorts(c.read(vncDisplayProvider.notifier), 'p:z:vm-a');

    expect(ports, [22, 3389, 5901]);
  });

  test('a VM with no remembered display is checked on 5900', () async {
    final c = ProviderContainer();
    addTearDown(c.dispose);

    final ports =
        await doctorPorts(c.read(vncDisplayProvider.notifier), 'p:z:vm-new');

    expect(ports, [22, 3389, 5900]);
  });
}
