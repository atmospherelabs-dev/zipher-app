import 'package:flutter_test/flutter_test.dart';
import 'package:zipher/pages/action/wallet_conversation.dart';

void main() {
  final address = 'u1${'a' * 100}';

  group('dollar parsing', () {
    test('accepts the usual ways of typing dollars', () {
      for (final t in [r'$5', r'$ 5', r'5$', '5 usd', '5 USD', '5 dollars', '5 dollar', '5 bucks']) {
        expect(WalletConversation.parseFiatCents(t), 500, reason: t);
      }
      expect(WalletConversation.parseFiatCents(r'$5.5'), 550);
      expect(WalletConversation.parseFiatCents(r'$0.99'), 99);
    });

    test('rejects ZEC amounts, extra decimals and zero', () {
      for (final t in ['5', '0.5 zec', r'$5.123', r'$0', r'$-5', '5 eur', r'$1e3']) {
        expect(WalletConversation.parseFiatCents(t), null, reason: t);
      }
    });
  });

  group('conversion', () {
    test('rounds to the nearest zatoshi with integer math', () {
      // $5 at $702.15/ZEC = 0.00712098555... ZEC, rounds up
      expect(WalletConversation.zatoshisForCents(500, 702.15), 712099);
      // $1 at $1/ZEC is exactly 1 ZEC.
      expect(WalletConversation.zatoshisForCents(100, 1), 100000000);
    });

    test('no price, a zero price or a sub-zatoshi amount gives nothing', () {
      expect(WalletConversation.zatoshisForCents(500, 0), null);
      expect(WalletConversation.zatoshisForCents(500, double.nan), null);
      expect(WalletConversation.zatoshisForCents(1, 1e12), null);
    });
  });

  group('send flow', () {
    test('"send \$5 to <address>" becomes ZEC at the current price', () {
      final c = WalletConversation(zecUsd: () => 702.15);
      final r = c.accept('send \$5 to $address');
      expect(r.request, isNotNull);
      expect(r.request!.zatoshis, 712099);
      expect(r.request!.fiatCents, 500);
      expect(r.request!.zecUsd, 702.15);
    });

    test('a dollar amount answers the "how much" question', () {
      final c = WalletConversation(zecUsd: () => 702.15);
      expect(c.accept('send to $address').prompt, contains('dollars'));
      final r = c.accept(r'$20');
      expect(r.request!.zatoshis, 2848394);
      expect(r.request!.fiatCents, 2000);
    });

    test('"max" sends everything spendable', () {
      final c = WalletConversation(zecUsd: () => 702.15);
      c.accept('send to $address');
      final r = c.accept('max');
      expect(r.request!.isMax, true);
      expect(r.request!.zatoshis, null);
    });

    test('without a price, dollars are refused with a clear reason', () {
      final c = WalletConversation(zecUsd: () => null);
      final r = c.accept('send \$5 to $address');
      expect(r.request, null);
      expect(r.prompt, contains('price'));
      expect(c.accept('0.01').request!.zatoshis, 1000000);
    });

    test('ZEC amounts still work exactly as before', () {
      final c = WalletConversation(zecUsd: () => 702.15);
      final r = c.accept('send 0.5 to $address');
      expect(r.request!.zatoshis, 50000000);
      expect(r.request!.fiatCents, null);
    });
  });

  group('live hint', () {
    test('converts whichever unit is typed', () {
      expect(WalletConversation.amountHint(r'$5', 702.15), '≈ 0.00712099 ZEC');
      expect(WalletConversation.amountHint('0.0071', 702.15), r'≈ $4.99');
      expect(WalletConversation.amountHint('send 1.5 to alice', 702.15),
          r'≈ $1,053.23');
      expect(WalletConversation.amountHint(r'send $5 to alice memo: hi', 702.15),
          '≈ 0.00712099 ZEC');
    });

    test('stays quiet for non-amounts or without a price', () {
      expect(WalletConversation.amountHint('balance', 702.15), null);
      expect(WalletConversation.amountHint('send to alice', 702.15), null);
      expect(WalletConversation.amountHint(r'$5', null), null);
    });
  });
}
