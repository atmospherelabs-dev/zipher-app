import 'package:flutter/material.dart';
import 'package:flutter_localizations/flutter_localizations.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:go_router/go_router.dart';
import 'package:zipher/generated/intl/messages.dart';
import 'package:zipher/pages/hitl/hitl_agent.dart';
import 'package:zipher/pages/scan.dart';
import 'package:zipher/router.dart';
import 'package:zipher/services/hitl_watch_service.dart';
import 'package:zipher/zipher_theme.dart';

/// Taps the button through the app's own routes. The Agent page covers the tab
/// bar, so the scanner must open above it, not inside the tab underneath.
void main() {
  GoRoute appRoute(String path) =>
      router.configuration.routes.whereType<GoRoute>().singleWhere((r) => r.path == path);

  testWidgets('Scan Pairing Code opens the scanner on top of the Agent page', (tester) async {
    HitlWatchService.instance.debugSetPaired(null);
    final app = GoRouter(navigatorKey: rootNavigatorKey, initialLocation: '/tab', routes: [
      StatefulShellRoute.indexedStack(
        builder: (_, __, shell) => Scaffold(body: shell),
        branches: [
          StatefulShellBranch(routes: [GoRoute(path: '/tab', builder: (_, __) => const Text('tab'))]),
        ],
      ),
      appRoute('/hitl/agent'),
      appRoute('/scan'),
    ]);
    await tester.pumpWidget(MaterialApp.router(
      theme: ZipherTheme.dark,
      localizationsDelegates: const [S.delegate, GlobalMaterialLocalizations.delegate, GlobalWidgetsLocalizations.delegate],
      supportedLocales: const [Locale("en")],
      routerConfig: app,
    ));
    await tester.pumpAndSettle();
    app.push('/hitl/agent');
    await tester.pumpAndSettle();
    await tester.tap(find.text('Scan Pairing Code'));
    await tester.pump(const Duration(seconds: 1));
    await tester.pump(const Duration(seconds: 1));

    final scanner = find.byType(ScanQRCodePage, skipOffstage: false);
    expect(scanner, findsOneWidget);
    expect(Navigator.of(tester.element(scanner)), same(rootNavigatorKey.currentState));
    expect(find.text('Or paste manually').hitTestable(), findsOneWidget);
    expect(find.byType(HitlAgentPage).hitTestable(), findsNothing);
  });
}
