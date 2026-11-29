import 'dart:convert';

import 'package:flutter_test/flutter_test.dart';
import 'package:zipher/pages/action/wallet_chat.dart';
import 'package:zipher/router.dart' show InvoicePayArgs;

String b64(String s) => base64Url.encode(utf8.encode(s)).replaceAll('=', '');

void main() {
  const addr =
      'u1kwma05examplexxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxeq69yc';

  test('a scanned CipherPay request opens the checkout, not a plain send', () {
    final uri = 'zcash:$addr?amount=0.00712028&memo=${b64('CP-FC167E0E')}';
    final route = specialCodeRoute(uri, testnet: false)!;
    expect(route.path, '/invoice/pay');
    expect((route.extra as InvoicePayArgs).invoiceRef, 'CP-FC167E0E');
  });

  test('a CipherPay checkout link opens the checkout', () {
    const link =
        'https://cipherpay.app/pay/3f2b8c1e-4d5a-4b6c-8e7f-0a1b2c3d4e5f';
    final route = specialCodeRoute(link, testnet: false)!;
    expect(route.path, '/invoice/pay');
    expect((route.extra as InvoicePayArgs).invoiceRef,
        '3f2b8c1e-4d5a-4b6c-8e7f-0a1b2c3d4e5f');
  });

  test('gift links and agent pairing codes open their own screens', () {
    expect(
        specialCodeRoute('https://zipher.to/gift#v=1&key=zgift1abc',
                testnet: false)!
            .path,
        '/gifts/claim');
    final pair = specialCodeRoute('zipher://pair?c=abc', testnet: false)!;
    expect(pair.path, null);
    expect(pair.event, 'agent_pairing');
  });

  test('an ordinary payment request stays a plain send', () {
    expect(
        specialCodeRoute('zcash:$addr?amount=1&memo=${b64('thanks')}',
            testnet: false),
        null);
    expect(specialCodeRoute(addr, testnet: false), null);
  });

  test('a testnet request with a CP- memo is an ordinary testnet payment', () {
    expect(
        specialCodeRoute('zcash-test:$addr?amount=1&memo=${b64('CP-FC167E0E')}',
            testnet: true),
        null);
  });
}
