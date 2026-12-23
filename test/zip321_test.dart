import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:zipher/accounts.dart';
import 'package:zipher/appsettings.dart';
import 'package:zipher/generated/intl/messages.dart';
import 'package:zipher/pages/accounts/send.dart';
import 'package:zipher/services/zip321.dart';

// Test vectors from ZIP 321.
const _sapling =
    'ztestsapling10yy2ex5dcqkclhc7z7yrnjq2z6feyjad56ptwlfgmy77dmaqqrl9gyhprdx59qgmsnyfska2kez';
const _transparent = 'tmEZhbWHTpdKMw5it8YDspUXSMGQyFwovpU';

void main() {
  group('parseZip321', () {
    test('single payment decodes amount, base64url memo and message', () {
      final p = parseZip321('zcash:$_sapling?amount=1'
          '&memo=VGhpcyBpcyBhIHNpbXBsZSBtZW1vLg'
          '&message=Thank%20you%20for%20your%20purchase');
      expect(p, hasLength(1));
      expect(p.single.address, _sapling);
      expect(p.single.amountZat, 100000000);
      expect(p.single.memo, 'This is a simple memo.');
      expect(p.single.message, 'Thank you for your purchase');
    });

    test('indexed parameters give every payment', () {
      final p = parseZip321('zcash:?address=$_transparent&amount=123.456'
          '&address.1=$_sapling&amount.1=0.789'
          '&memo.1=VGhpcyBpcyBhIHVuaWNvZGUgbWVtbyDinKjwn6aE8J-PhvCfjok');
      expect(p, hasLength(2));
      expect(p[0].address, _transparent);
      expect(p[0].amountZat, 12345600000);
      expect(p[1].address, _sapling);
      expect(p[1].amountZat, 78900000);
      expect(p[1].memo, 'This is a unicode memo ✨🦄🏆🎉');
    });

    test('amounts are exact to the zatoshi', () {
      expect(
          parseZip321('zcash:$_sapling?amount=0.00000001').single.amountZat, 1);
      expect(
          parseZip321('zcash:$_sapling?amount=20999999.99999999')
              .single
              .amountZat,
          2099999999999999);
    });

    for (final bad in {
      'duplicate parameter': 'zcash:$_sapling?amount=1&amount=2',
      'path and unindexed address': 'zcash:$_sapling?address=$_sapling',
      'nine decimals': 'zcash:$_sapling?amount=1.000000001',
      'negative amount': 'zcash:$_sapling?amount=-1',
      'amount over supply': 'zcash:$_sapling?amount=21000000.00000001',
      'memo to transparent': 'zcash:$_transparent?memo=VGVzdA',
      'padded memo': 'zcash:$_sapling?memo=VGVzdA==',
      'unknown required parameter': 'zcash:$_sapling?req-future=1',
      'payment without address': 'zcash:$_sapling?amount.1=1',
      'index zero': 'zcash:?address.0=$_sapling',
      'leading zero index': 'zcash:?address.01=$_sapling',
      'bad percent encoding': 'zcash:$_sapling?message=%zz',
      'no recipient': 'zcash:',
      'amount without value': 'zcash:$_sapling?amount',
      'other scheme': 'bitcoin:$_sapling',
    }.entries) {
      test('rejects ${bad.key}', () {
        expect(() => parseZip321(bad.value), throwsA(isA<Zip321Exception>()));
      });
    }

    test('ignores unknown optional parameters', () {
      expect(parseZip321('zcash:$_sapling?future').single.address, _sapling);
      expect(parseZip321('zcash:$_sapling?future=1').single.address, _sapling);
    });
  });

  group('buildZip321', () {
    test('requests Zipher creates read back exactly', () {
      for (final zat in [1, 100000000, 12345678, 150000000, 2099999999999999]) {
        final uri = buildZip321(
            address: _sapling, amountZat: zat, memo: 'Dîner & café ✨ 50%');
        final p = parseZip321(uri).single;
        expect(p.address, _sapling);
        expect(p.amountZat, zat);
        expect(p.memo, 'Dîner & café ✨ 50%');
      }
      expect(
          buildZip321(address: _sapling, amountZat: 150000000, testnet: true),
          'zcash-test:$_sapling?amount=1.5');
    });

    test('refuses a memo the address cannot receive', () {
      expect(() => buildZip321(address: _transparent, amountZat: 1, memo: 'hi'),
          throwsA(isA<Zip321Exception>()));
      expect(
          () => buildZip321(address: _sapling, amountZat: 1, memo: 'é' * 257),
          throwsA(isA<Zip321Exception>()));
    });
  });

  group('SendContext.fromZip321', () {
    test('refuses requests with several payments', () {
      expect(
          () => SendContext.fromZip321(
              'zcash:?address=$_sapling&address.1=$_sapling'),
          throwsA(isA<Zip321Exception>().having(
              (e) => e.message, 'message', contains('several recipients'))));
    });

    test('decodes the memo instead of using base64url text', () {
      final sc = SendContext.fromZip321('zcash:$_sapling?memo=VGVzdA',
          fromExternalLink: true);
      expect(sc.memo?.memo, 'Test');
      expect(sc.fromExternalLink, isTrue);
    });
  });

  group('Quick Send from a link', () {
    setUp(() {
      appSettings.defaults();
      aa = ActiveAccount2(
          coin: 0, id: 1, name: 'Test', address: '', canPay: true);
      aa.poolBalances = PoolBalance(sapling: 100000000);
    });
    tearDown(() => aa = nullAccount);

    Future<void> pump(WidgetTester tester, SendContext sc) async {
      await tester.pumpWidget(MaterialApp(
          localizationsDelegates: const [S.delegate],
          home: QuickSendPage(sendContext: sc)));
      await tester.pumpAndSettle();
    }

    testWidgets('says it was filled from a link and shows the whole address',
        (tester) async {
      await pump(
          tester,
          SendContext.fromZip321('zcash:$_sapling?amount=1',
              fromExternalLink: true));
      expect(find.byKey(const Key('externalLinkNotice')), findsOneWidget);
      final field =
          tester.widget<TextField>(find.byKey(const Key('quickSendAddress')));
      expect(field.controller!.text, _sapling);
      expect(field.maxLines, isNull);
      expect(tester.takeException(), isNull);
    });

    testWidgets('no link notice for an in-app send', (tester) async {
      await pump(tester, SendContext.fromZip321('zcash:$_sapling?amount=1'));
      expect(find.byKey(const Key('externalLinkNotice')), findsNothing);
      expect(tester.takeException(), isNull);
    });
  });
}
