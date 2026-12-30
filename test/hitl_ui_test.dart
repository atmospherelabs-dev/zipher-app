import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:zipher/pages/hitl/hitl_agent.dart';
import 'package:zipher/pages/hitl/hitl_approve.dart';
import 'package:zipher/pages/hitl/hitl_pair.dart';
import 'package:zipher/pages/hitl/hitl_widgets.dart';
import 'package:zipher/services/hitl_watch_service.dart';
import 'package:zipher/src/rust/api/engine_api.dart';
import 'package:zipher/zipher_theme.dart';

/// Renders the agent-approval screens. With ZIPHER_HITL_UI_CAPTURE=<dir> set,
/// loads macOS system fonts (what iOS shows) and writes PNGs to that directory.
void main() {
  final capture = Platform.environment['ZIPHER_HITL_UI_CAPTURE'];

  Future<void> loadFonts(WidgetTester tester) async {
    if (capture == null) return;
    await tester.runAsync(() async {
      Future<ByteData> f(String path) =>
          File(path).readAsBytes().then((b) => ByteData.sublistView(b));
      for (final family in ['Roboto', 'Inter', '.SF UI Text', '.SF UI Display']) {
        await (FontLoader(family)..addFont(f('/System/Library/Fonts/SFNS.ttf'))).load();
      }
      await (FontLoader('JetBrainsMono')..addFont(f('/System/Library/Fonts/SFNSMono.ttf'))).load();
      await (FontLoader('MaterialIcons')
            ..addFont(rootBundle.load('fonts/MaterialIcons-Regular.otf')))
          .load();
    });
  }

  Future<void> shoot(WidgetTester tester, String name, Widget page, [void Function()? verify]) async {
    tester.view.physicalSize = const Size(393, 852);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    await loadFonts(tester);
    final boundary = GlobalKey();
    await tester.pumpWidget(RepaintBoundary(
      key: boundary,
      child: MaterialApp(debugShowCheckedModeBanner: false, theme: ZipherTheme.dark, home: page),
    ));
    await tester.pump(const Duration(milliseconds: 600));
    await tester.pump(const Duration(milliseconds: 600));
    expect(tester.takeException(), isNull);
    verify?.call();
    if (capture != null) {
      await tester.runAsync(() async {
        final render = boundary.currentContext!.findRenderObject() as RenderRepaintBoundary;
        final image = await render.toImage(pixelRatio: 3);
        final bytes = await image.toByteData(format: ui.ImageByteFormat.png);
        await File('$capture/$name.png').writeAsBytes(bytes!.buffer.asUint8List());
        image.dispose();
      });
    }
    await tester.pumpWidget(const SizedBox());
  }

  final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
  final request = HitlRequest(
    approvalId: '0123456789abcdef0123456789abcdef',
    network: 'main',
    address: 'u1qx7k3m9wz2vpr5hd8lyn4ecaf6tjgs0ux3wq8m2n7vldk9pz4h6rc5ty8gj2fe3sa0kw7xnl',
    amount: BigInt.from(150000000),
    fee: BigInt.from(10000),
    memo: 'Invoice #1042 — hosting for December',
    contextId: 'order-1042',
    tool: 'propose_send',
    createdAt: BigInt.from(now - 48),
    expiresAt: BigInt.from(now + 252),
    publicAddress: false,
    requestJson: '{}',
  );

  testWidgets('approval review', (tester) async {
    HitlWatchService.instance.debugSetPaired('Claude on MacBook Pro');
    await shoot(tester, '1-approve-review', HitlApprovePage(request: request), () {
      expect(find.text('1.5 ZEC'), findsOneWidget);
      expect(find.text('+ 0.0001 ZEC network fee'), findsOneWidget);
      expect(find.text('Your agent’s wallet, on your computer'), findsOneWidget);
      expect(find.text('Approve'), findsOneWidget);
      expect(find.textContaining('u1qx 7k3m'), findsOneWidget);
      // The countdown stays in view above the buttons.
      final countdown = tester.getRect(find.textContaining(RegExp(r'^\d:\d\d$')));
      expect(countdown.bottom, lessThan(tester.getRect(find.text('Approve')).top));
      expect(find.ancestor(of: find.byType(LinearProgressIndicator), matching: find.byType(ListView)), findsNothing);
    });
  });

  testWidgets('shop and public address are shown', (tester) async {
    HitlWatchService.instance.debugSetPaired('Claude on MacBook Pro');
    final shop = HitlRequest(
      approvalId: 'b' * 32,
      network: 'test',
      address: 'tmGys6dBuEGjch5LFnhdo5gpSa7jiNRWse6',
      publicAddress: true,
      amount: BigInt.from(5),
      fee: BigInt.from(10000),
      memo: 'CP-AB12CD34',
      tool: 'pay_invoice',
      invoiceId: 'inv',
      shop: 'Café Zec (cafe.example)',
      item: 'Two coffees',
      createdAt: BigInt.from(now - 5),
      expiresAt: BigInt.from(now + 295),
      requestJson: '{}',
    );
    await shoot(tester, '1b-approve-shop', HitlApprovePage(request: shop), () {
      expect(find.textContaining('This is a public address'), findsOneWidget);
      expect(find.text('Total 0.00010005 TAZ'), findsOneWidget);
    });
  });

  testWidgets('approve waits a moment, and a withdrawn request closes', (tester) async {
    HitlWatchService.instance.debugSetPaired('Claude on MacBook Pro');
    await tester.pumpWidget(MaterialApp(theme: ZipherTheme.dark, home: HitlApprovePage(request: request)));
    bool blocked() => tester
        .widgetList<IgnorePointer>(find.ancestor(of: find.text('Approve'), matching: find.byType(IgnorePointer)))
        .any((w) => w.ignoring);
    await tester.pump(const Duration(milliseconds: 1000));
    expect(blocked(), isTrue);
    await tester.pump(const Duration(milliseconds: 700));
    expect(blocked(), isFalse);
    HitlWatchService.instance.withdrawn.value = 'another';
    await tester.pump();
    expect(find.text('No longer needed'), findsNothing);
    HitlWatchService.instance.withdrawn.value = request.approvalId;
    await tester.pump(const Duration(milliseconds: 400));
    expect(find.text('No longer needed'), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(seconds: 3));
    HitlWatchService.instance.withdrawn.value = null;
  });

  testWidgets('a clock that is off does not make a request look expired', (tester) async {
    HitlWatchService.instance.debugSetPaired('Claude on MacBook Pro');
    final behind = HitlRequest(
      approvalId: 'c' * 32, network: 'main', address: 'u1x', publicAddress: false, amount: BigInt.one, fee: BigInt.one,
      tool: 'propose_send', createdAt: BigInt.from(now - 700), expiresAt: BigInt.from(now - 400), requestJson: '{}',
    );
    await tester.pumpWidget(MaterialApp(theme: ZipherTheme.dark, home: HitlApprovePage(request: behind)));
    await tester.pump(const Duration(seconds: 2));
    expect(find.textContaining('This request expired'), findsNothing);
    expect(find.text('Approve'), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('the recipient comes before the shop, also with large text', (tester) async {
    tester.view.physicalSize = const Size(393, 2000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final shop = HitlRequest(
      approvalId: 'd' * 32, network: 'main', address: 't1abc', publicAddress: true, amount: BigInt.one, fee: BigInt.one,
      memo: 'CP-1', contextId: 'x', tool: 'pay_invoice', invoiceId: 'i', shop: 'Shop', item: 'Item',
      createdAt: BigInt.from(now), expiresAt: BigInt.from(now + 300), requestJson: '{}',
    );
    await tester.pumpWidget(MaterialApp(
      theme: ZipherTheme.dark,
      builder: (context, child) => MediaQuery(
          data: MediaQuery.of(context).copyWith(textScaler: const TextScaler.linear(1.5)), child: child!),
      home: HitlApprovePage(request: shop),
    ));
    await tester.pump(const Duration(seconds: 2));
    expect(tester.takeException(), isNull);
    expect(find.textContaining('The shop wrote this'), findsOneWidget);
    expect(tester.getTopLeft(find.text('To')).dy, lessThan(tester.getTopLeft(find.text('Shop').first).dy));
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('another relay is pointed out', (tester) async {
    HitlWatchService.instance.debugSetPaired(null);
    final preview = HitlPairingPreview(
        relayHost: 'relay.example', defaultRelay: false, agentName: 'Claude', checkCode: '482915');
    await shoot(tester, '0c-pair-other-relay', HitlPairPage(args: HitlPairingArgs('zipher://pair?v=2', preview)), () {
      expect(find.textContaining('uses its own relay: relay.example'), findsOneWidget);
    });
  });

  test('errors are put in words', () {
    expect(hitlMessage('AnyhowException(This request was already answered.)'), 'This request was already answered.');
    expect(hitlMessage('AnyhowException(Relay returned 500)\nStack backtrace: x'), startsWith('Couldn’t reach'));
  });

  testWidgets('pairing confirmation', (tester) async {
    final preview = HitlPairingPreview(
      relayHost: 'relay.atmospherelabs.dev',
      defaultRelay: true,
      agentName: 'Claude on MacBook Pro',
      checkCode: '482915',
    );
    HitlWatchService.instance.debugSetPaired(null);
    await shoot(tester, '0-pair-confirm',
        HitlPairPage(args: HitlPairingArgs('zipher://pair?v=2', preview)), () {
      expect(find.text('482 915'), findsOneWidget);
      expect(find.textContaining('Replaces'), findsNothing);
    });
  });

  testWidgets('notifications choice', (tester) async {
    await shoot(
      tester,
      '3-push-choice',
      Scaffold(
        backgroundColor: ZipherColors.bg,
        body: SafeArea(child: HitlPushChoice(agentName: 'Claude on MacBook Pro', onDone: () async {})),
      ),
      () {
        expect(find.text('Turn On Notifications'), findsOneWidget);
        expect(find.textContaining('The relay doesn’t keep it'), findsOneWidget);
      },
    );
  });

  testWidgets('confirm on computer', (tester) async {
    final preview = HitlPairingPreview(
      relayHost: 'relay.atmospherelabs.dev',
      defaultRelay: true,
      agentName: 'Claude on MacBook Pro',
      checkCode: '482915',
    );
    await shoot(tester, '0b-confirm-computer',
        HitlPairPage(args: HitlPairingArgs('zipher://pair?v=2', preview), debugPairedCode: '730148'), () {
      expect(find.text('Confirm on your computer'), findsOneWidget);
      expect(find.text('730 148'), findsOneWidget);
      expect(find.textContaining('Waiting for your computer'), findsOneWidget);
    });
  });

  test('the pairing scanner takes only pairing codes', () {
    expect(hitlPairingCodeProblem('zipher://pair?v=2&r=x'), isNull);
    expect(hitlPairingCodeProblem(' zipher://pair?v=2&r=x\n'), isNull);
    for (final other in [null, '', 'zcash:u1abc', 'https://example.com/zipher://pair?']) {
      expect(hitlPairingCodeProblem(other), isNotNull);
    }
  });

  testWidgets('agent screen', (tester) async {
    HitlWatchService.instance.debugSetPaired('Claude on MacBook Pro');
    await shoot(tester, '4-agent', const HitlAgentPage(), () {
      expect(find.text('Claude on MacBook Pro'), findsOneWidget);
      expect(find.text('Unpair Agent'), findsOneWidget);
      expect(find.textContaining('Can’t send from this phone'), findsOneWidget);
      expect(find.textContaining('Pays from its own wallet'), findsOneWidget);
    });
    HitlWatchService.instance.debugSetPaired(null);
    await shoot(tester, '4b-agent-none', const HitlAgentPage(), () {
      expect(find.text('No agent paired'), findsOneWidget);
      expect(find.text('Scan Pairing Code'), findsOneWidget);
    });
  });

  testWidgets('the open agent page follows the notification setting', (tester) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    HitlWatchService.instance.debugSetPaired('Claude on MacBook Pro');
    tester.view.physicalSize = const Size(393, 1600);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    await tester.pumpWidget(MaterialApp(theme: ZipherTheme.dark, home: const HitlAgentPage()));
    expect(find.textContaining('Off. Requests appear'), findsOneWidget);
    HitlWatchService.instance.push.value = true;
    await tester.pump();
    expect(find.textContaining('Off. Requests appear'), findsNothing);
    HitlWatchService.instance.push.value = false;
    await tester.pumpWidget(const SizedBox());
    debugDefaultTargetPlatformOverride = null;
  });

  testWidgets('approved confirmation', (tester) async {
    await shoot(
      tester,
      '2-approved',
      const Scaffold(
        backgroundColor: ZipherColors.bg,
        body: HitlDone(
          icon: Icons.check_rounded,
          color: ZipherColors.green,
          title: 'Approved',
          subtitle: 'Your agent will send it now.',
        ),
      ),
    );
  });

  test('zatoshi formatting is exact', () {
    expect(formatZat(BigInt.from(150000000)), '1.5');
    expect(formatZat(BigInt.from(10000)), '0.0001');
    expect(formatZat(BigInt.from(1)), '0.00000001');
    expect(formatZat(BigInt.parse('2100000000000000')), '21000000');
    expect(groupAddress('u1abcdefg'), 'u1ab cdef g');
  });
}
