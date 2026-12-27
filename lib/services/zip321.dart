import 'dart:convert';

/// One payment in a ZIP 321 payment request.
class Zip321Payment {
  String address;
  int amountZat;
  String memo;
  String? label;
  String? message;

  Zip321Payment({
    required this.address,
    this.amountZat = 0,
    this.memo = '',
    this.label,
    this.message,
  });
}

/// A payment request that does not follow ZIP 321.
class Zip321Exception implements Exception {
  final String message;
  const Zip321Exception(this.message);

  @override
  String toString() => message;
}

const _zatPerZec = 100000000;
const _maxZat = 21000000 * _zatPerZec;
const _maxMemoBytes = 512;
const _definedParams = {'address', 'amount', 'memo', 'label', 'message'};
final _paramName = RegExp(r'^([A-Za-z0-9+-]+)(?:\.([1-9][0-9]{0,3}))?$');
final _amount = RegExp(r'^([0-9]+)(?:\.([0-9]{1,8}))?$');

/// Whether [uri] uses a Zcash payment request scheme.
bool isZcashPaymentUri(String uri) {
  final lower = uri.trimLeft().toLowerCase();
  return lower.startsWith('zcash:') || lower.startsWith('zcash-test:');
}

/// Parses a ZIP 321 payment request strictly.
///
/// Returns every payment, ordered by payment index. Throws [Zip321Exception]
/// for anything ZIP 321 says to reject: duplicate or malformed parameters,
/// unknown `req-` parameters, a payment without an address, an amount that
/// is not an exact ZEC decimal, a memo that is not base64url, or a memo for
/// a transparent address. Memos are returned decoded as UTF-8 text.
List<Zip321Payment> parseZip321(String uri) {
  final s = uri.trim();
  if (!isZcashPaymentUri(s)) {
    throw const Zip321Exception('Not a Zcash payment request');
  }
  final afterScheme = s.substring(s.indexOf(':') + 1);
  final qIdx = afterScheme.indexOf('?');
  final pathAddress =
      _decode(qIdx == -1 ? afterScheme : afterScheme.substring(0, qIdx));
  final query = qIdx == -1 ? '' : afterScheme.substring(qIdx + 1);

  // index -> parameter name -> value
  final params = <int, Map<String, String>>{};
  if (pathAddress.isNotEmpty) {
    params[0] = {'address': pathAddress};
  }

  if (query.isNotEmpty) {
    for (final part in query.split('&')) {
      // ZIP 321 lets parameters it does not define omit "=value".
      final eq = part.indexOf('=');
      final match =
          _paramName.firstMatch(eq == -1 ? part : part.substring(0, eq));
      if (match == null) {
        throw const Zip321Exception('Malformed parameter in payment request');
      }
      final name = match.group(1)!;
      final index = match.group(2) == null ? 0 : int.parse(match.group(2)!);
      if (eq == -1 && _definedParams.contains(name)) {
        throw Zip321Exception('Payment request has no value for "$name"');
      }
      final value = eq == -1 ? '' : _decode(part.substring(eq + 1));
      final forIndex = params.putIfAbsent(index, () => {});
      if (forIndex.containsKey(name)) {
        throw Zip321Exception(
            'Payment request repeats "$name"${index == 0 ? '' : ' for payment $index'}');
      }
      forIndex[name] = value;
    }
  }

  if (params.isEmpty) {
    throw const Zip321Exception('Payment request has no recipient');
  }

  final payments = <Zip321Payment>[];
  for (final index in params.keys.toList()..sort()) {
    final p = params[index]!;
    final which = index == 0 ? 'Payment' : 'Payment $index';
    for (final name in p.keys) {
      if (name.startsWith('req-')) {
        throw Zip321Exception(
            'Payment request needs "$name", which Zipher does not support');
      }
    }
    final address = p['address'] ?? '';
    if (address.isEmpty) {
      throw Zip321Exception('$which has no address');
    }
    final amountZat = p['amount'] == null ? 0 : _parseAmount(p['amount']!);
    var memo = '';
    if (p['memo'] != null) {
      if (_isTransparent(address)) {
        throw Zip321Exception(
            '$which has a memo, but transparent addresses cannot receive one');
      }
      memo = _decodeMemo(p['memo']!);
    }
    payments.add(Zip321Payment(
      address: address,
      amountZat: amountZat,
      memo: memo,
      label: p['label'],
      message: p['message'],
    ));
  }
  return payments;
}

/// Builds a ZIP 321 request for one payment, in the form [parseZip321] reads.
///
/// Throws [Zip321Exception] if the memo cannot be sent to [address].
String buildZip321({
  required String address,
  required int amountZat,
  String memo = '',
  bool testnet = false,
}) {
  final whole = amountZat ~/ _zatPerZec;
  final frac = (amountZat % _zatPerZec)
      .toString()
      .padLeft(8, '0')
      .replaceFirst(RegExp(r'0+$'), '');
  final amount = frac.isEmpty ? '$whole' : '$whole.$frac';
  var uri = '${testnet ? 'zcash-test' : 'zcash'}:$address?amount=$amount';
  if (memo.isNotEmpty) {
    if (_isTransparent(address)) {
      throw const Zip321Exception('Transparent addresses cannot receive memos');
    }
    final bytes = utf8.encode(memo);
    if (bytes.length > _maxMemoBytes) {
      throw const Zip321Exception('The memo is too long');
    }
    uri += '&memo=${base64Url.encode(bytes).replaceAll('=', '')}';
  }
  return uri;
}

String _decode(String v) {
  try {
    return Uri.decodeComponent(v);
  } catch (_) {
    throw const Zip321Exception('Malformed encoding in payment request');
  }
}

// t1/t3 (mainnet), tm/t2 (testnet) and tex1 (ZIP 320) are all transparent.
bool _isTransparent(String address) => address.toLowerCase().startsWith('t');

int _parseAmount(String v) {
  final m = _amount.firstMatch(v);
  if (m == null) {
    throw Zip321Exception('Invalid amount "$v" in payment request');
  }
  final whole = BigInt.parse(m.group(1)!);
  final frac = BigInt.parse((m.group(2) ?? '').padRight(8, '0'));
  final zat = whole * BigInt.from(_zatPerZec) + frac;
  if (zat > BigInt.from(_maxZat)) {
    throw const Zip321Exception('Amount in payment request is too large');
  }
  return zat.toInt();
}

String _decodeMemo(String v) {
  if (v.contains('=') || !RegExp(r'^[A-Za-z0-9_-]*$').hasMatch(v)) {
    throw const Zip321Exception('Memo in payment request is not base64url');
  }
  final List<int> bytes;
  try {
    bytes = base64Url.decode(base64Url.normalize(v));
  } catch (_) {
    throw const Zip321Exception('Memo in payment request is not base64url');
  }
  if (bytes.length > _maxMemoBytes) {
    throw const Zip321Exception('Memo in payment request is too long');
  }
  try {
    return utf8.decode(bytes);
  } catch (_) {
    throw const Zip321Exception('Memo in payment request is not text');
  }
}
