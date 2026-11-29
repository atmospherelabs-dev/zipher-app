/// Local, deterministic routing. Conversation text never leaves the device.
/// This collects a request; address/network checks and signing belong to the
/// wallet engine, and a complete request still requires explicit review.
enum WalletCommand {
  send,
  receive,
  swap,
  balance,
  pools,
  privacy,
  torOn,
  torOff,
  nym,
  vpn,
  history,
  memos,
  clear,
  help,
  cancel,
  unknown
}

class WalletRequest {
  final WalletCommand command;
  final int? zatoshis;
  final String? recipient;
  final String? token;

  /// Destination network named in a swap request, as typed.
  final String? network;
  final String? memo;

  /// A swap amount was typed but is not an exact ZEC amount.
  final bool unreadAmount;

  /// The amount was typed in dollars: these cents, converted to [zatoshis]
  /// at [zecUsd]. The review shows the same price, so it reads what was typed.
  final int? fiatCents;
  final double? zecUsd;

  /// Send everything spendable; the engine works out the exact amount.
  final bool isMax;

  const WalletRequest(this.command,
      {this.zatoshis,
      this.recipient,
      this.token,
      this.network,
      this.memo,
      this.unreadAmount = false,
      this.fiatCents,
      this.zecUsd,
      this.isMax = false});

  bool get hasAmount => zatoshis != null || isMax;

  WalletRequest withFields({int? zatoshis, String? recipient, String? token}) =>
      WalletRequest(command,
          zatoshis: zatoshis ?? this.zatoshis,
          recipient: recipient ?? this.recipient,
          token: token ?? this.token,
          memo: memo,
          fiatCents: fiatCents,
          zecUsd: zecUsd,
          isMax: isMax);

  WalletRequest withAmount(TypedAmount a) => WalletRequest(command,
      zatoshis: a.zatoshis,
      recipient: recipient,
      token: token,
      memo: memo,
      fiatCents: a.fiatCents,
      zecUsd: a.zecUsd,
      isMax: a.isMax);
}

/// An amount as typed: ZEC, dollars at a price snapshot, or everything.
typedef TypedAmount = ({
  int? zatoshis,
  int? fiatCents,
  double? zecUsd,
  bool isMax
});

class ConversationReply {
  final String? prompt;
  final WalletRequest? request;
  const ConversationReply({this.prompt, this.request});
}

/// A saved Zcash contact the send flow can resolve a typed name to.
typedef ZcashContact = ({String name, String address});

class WalletConversation {
  WalletConversation({this.zcashContacts, this.zecUsd});

  WalletRequest? pending;

  /// The current ZEC price in dollars, or null when there is none (testnet,
  /// offline). Dollar amounts are only accepted with a price.
  final double? Function()? zecUsd;

  /// Saved Zcash contacts, read when a name is typed as the recipient.
  final List<ZcashContact> Function()? zcashContacts;

  /// Contacts whose name equals [text], ignoring case and outer spaces.
  /// Exact matches only: a payment must never go to a guessed contact.
  List<ZcashContact> contactsNamed(String text) {
    final wanted = text.trim().toLowerCase();
    if (wanted.isEmpty) return const [];
    return [
      for (final c in zcashContacts?.call() ?? const <ZcashContact>[])
        if (c.name.trim().toLowerCase() == wanted && c.address.isNotEmpty) c
    ];
  }

  /// What to say when a typed name is not exactly one contact.
  static String _unknownContact(String name, int matches) => matches > 1
      ? 'More than one contact is named “$name”. Paste the address you mean.'
      : 'No contact named “$name”. Paste their Zcash address, or type a contact’s name.';

  static WalletCommand command(String text) {
    final s = text.trim().toLowerCase().replaceFirst(RegExp(r'^/'), '');
    if (RegExp(r'^(cancel|stop|never mind|nevermind|start over)$')
        .hasMatch(s)) {
      return WalletCommand.cancel;
    }
    if (RegExp(r'^(?:clear|clear chat|clear conversation|reset chat|new chat)$')
        .hasMatch(s)) return WalletCommand.clear;
    if (RegExp(
            r'^(?:(?:show|read)(?: me)? )?(?:(?:my|the) )?(?:latest |recent )?(?:memos|messages|inbox)$')
        .hasMatch(s)) return WalletCommand.memos;
    // Exact privacy commands cannot capture payment memos or addresses.
    if (RegExp(
            r'^(?:please )?(?:activate|enable|use|turn on|connect to) tor$|^tor on$')
        .hasMatch(s)) return WalletCommand.torOn;
    if (RegExp(
            r'^(?:please )?(?:disable|deactivate|turn off|disconnect from) tor$|^tor off$')
        .hasMatch(s)) return WalletCommand.torOff;
    if (RegExp(
            r'^(?:(?:activate|enable|use|turn on|connect to) )?nym(?: vpn)?$')
        .hasMatch(s)) return WalletCommand.nym;
    if (RegExp(r'^(?:(?:activate|enable|use|turn on|connect to) )?(?:a )?vpn$')
        .hasMatch(s)) return WalletCommand.vpn;
    if (RegExp(
            r'^(?:privacy|network privacy|connection|connection status|tor|tor status)$')
        .hasMatch(s)) return WalletCommand.privacy;
    // Whole words, before broad read-only phrases. An address containing a
    // command substring must never change the intended operation.
    if (RegExp(r'\b(send|transfer|pay)\b').hasMatch(s))
      return WalletCommand.send;
    if (RegExp(r'\b(swap|convert|exchange)\b').hasMatch(s))
      return WalletCommand.swap;
    if (RegExp(
            r'^(?:\d*\.)?\d+\s*(?:zec|zcash)\s+(?:to|into|for)\s+\$?[a-z][a-z0-9.]{0,11}(?:\s+(?:on\s+)?[a-z][a-z0-9 ]{1,24}|\s*\([a-z0-9 ]{2,24}\))?$')
        .hasMatch(s)) {
      return WalletCommand.swap;
    }
    if (RegExp(
            r'\b(receive|receiveing|receiving|reveice|recieve|deposit|addresses|address|qr)\b')
        .hasMatch(s)) {
      return WalletCommand.receive;
    }
    if (RegExp(r'\b(pool|pools|breakdown|repartition)\b|where.*(?:zec|zcash)')
        .hasMatch(s)) return WalletCommand.pools;
    if (RegExp(
            r'\b(balances|balance|bal)\b|how much (?:do i have|zec do i have)')
        .hasMatch(s)) {
      return WalletCommand.balance;
    }
    if (RegExp(r'\b(history|transactions|activity)\b').hasMatch(s))
      return WalletCommand.history;
    if (s == '?' || RegExp(r'\b(help|hello|hi)\b|what can').hasMatch(s))
      return WalletCommand.help;
    return WalletCommand.unknown;
  }

  /// Exact decimal conversion: reject rounding, signs, exponent notation and
  /// ambiguous separators. No floating point arithmetic on payment amounts.
  static int? parseZatoshis(String text) {
    final match = RegExp(
            r'^(\d+(?:\.\d{1,8})?|\.\d{1,8})(?:\s*(?:zec|zcash))?$',
            caseSensitive: false)
        .firstMatch(text.trim());
    if (match == null) return null;
    final parts = match.group(1)!.split('.');
    final whole = BigInt.tryParse(parts[0].isEmpty ? '0' : parts[0]);
    if (whole == null) return null;
    final fractional = parts.length == 2 ? parts[1] : '';
    final amount = whole * BigInt.from(100000000) +
        BigInt.parse(fractional.padRight(8, '0'));
    if (amount <= BigInt.zero || amount > BigInt.from(2100000000000000))
      return null;
    return amount.toInt();
  }

  /// Dollars as typed: "\$5", "\$5.50", "5\$", "5 usd", "5 dollars",
  /// "5 bucks". At most two decimals; returns cents. Exact, no floats.
  static int? parseFiatCents(String text) {
    final t = text.trim();
    final m = RegExp(
            r'^\$\s*(\d{1,9}(?:\.\d{1,2})?)$|^(\d{1,9}(?:\.\d{1,2})?)\s*(?:\$|usd|dollars?|bucks?)$',
            caseSensitive: false)
        .firstMatch(t);
    if (m == null) return null;
    final parts = (m.group(1) ?? m.group(2))!.split('.');
    final cents = int.parse(parts[0]) * 100 +
        (parts.length == 2 ? int.parse(parts[1].padRight(2, '0')) : 0);
    return cents > 0 ? cents : null;
  }

  /// Zatoshis for [cents] at [zecUsd] dollars per ZEC, rounded to the nearest
  /// zatoshi. The price is the only inexact input: it is taken to a millionth
  /// of a dollar, then everything is integer arithmetic.
  static int? zatoshisForCents(int cents, double zecUsd) {
    if (!zecUsd.isFinite || zecUsd <= 0) return null;
    final micro = BigInt.from((zecUsd * 1e6).round());
    if (micro <= BigInt.zero) return null;
    // zat = cents/100 / price * 1e8 = cents * 1e12 / micro
    final num = BigInt.from(cents) * BigInt.from(10).pow(12);
    final zat = (num + micro ~/ BigInt.two) ~/ micro;
    if (zat <= BigInt.zero || zat > BigInt.from(2100000000000000)) return null;
    return zat.toInt();
  }

  static bool _isMaxWord(String t) =>
      RegExp(r'^(max|maximum|all|everything|all of it)$', caseSensitive: false)
          .hasMatch(t.trim());

  /// Reads an amount in ZEC, dollars or "max". Null when it isn't one; a
  /// dollar amount without a price is reported through [problem].
  TypedAmount? _amount(String text, void Function(String) problem) {
    final zats = parseZatoshis(text);
    if (zats != null) {
      return (zatoshis: zats, fiatCents: null, zecUsd: null, isMax: false);
    }
    if (_isMaxWord(text)) {
      return (zatoshis: null, fiatCents: null, zecUsd: null, isMax: true);
    }
    final cents = parseFiatCents(text);
    if (cents == null) return null;
    final price = zecUsd?.call();
    if (price == null) {
      problem('Dollar amounts need the current ZEC price, which isn’t '
          'available right now. Enter the amount in ZEC, like 0.01.');
      return null;
    }
    final converted = zatoshisForCents(cents, price);
    if (converted == null) {
      problem('That dollar amount is too small to send. Enter a larger one.');
      return null;
    }
    return (zatoshis: converted, fiatCents: cents, zecUsd: price, isMax: false);
  }

  /// Live conversion for what is being typed: "≈ \$5.00" under a ZEC amount,
  /// "≈ 0.00712 ZEC" under a dollar amount. Reads a bare amount or the
  /// amount in "send … to …". Null when there is nothing to convert.
  static String? amountHint(String text, double? zecUsd) {
    if (zecUsd == null || zecUsd <= 0) return null;
    var body = text.trim();
    final isSend = RegExp(r'^/?(send|pay|transfer)\b', caseSensitive: false)
        .hasMatch(body);
    if (isSend) {
      body = body
          .replaceFirst(
              RegExp(r'^/?(send|pay|transfer)\s*', caseSensitive: false), '')
          .replaceFirst(RegExp(r'\s+memo\s*:.*$', caseSensitive: false), '')
          .replaceFirst(RegExp(r'\s+(to|into)\s+.*$', caseSensitive: false), '')
          .trim();
    }
    if (body.isEmpty) return null;
    final cents = parseFiatCents(body);
    if (cents != null) {
      final z = zatoshisForCents(cents, zecUsd);
      return z == null ? null : '≈ ${formatZec(z)} ZEC';
    }
    final z = parseZatoshis(body);
    if (z == null) return null;
    // Cents = zat × price-in-millionths ÷ 10^12, rounded half up, in integers.
    final micro = BigInt.from((zecUsd * 1e6).round());
    final usdCents = ((BigInt.from(z) * micro + BigInt.from(500000000000)) ~/
            BigInt.from(1000000000000))
        .toInt();
    if (usdCents < 1) return '≈ <\$0.01';
    final whole = (usdCents ~/ 100).toString().replaceAllMapped(
        RegExp(r'\B(?=(\d{3})+(?!\d))'), (_) => ',');
    return '≈ \$$whole.${(usdCents % 100).toString().padLeft(2, '0')}';
  }

  static String formatZec(int value) {
    final amount = value.abs();
    final fraction = (amount % 100000000)
        .toString()
        .padLeft(8, '0')
        .replaceFirst(RegExp(r'0+$'), '');
    return '${value < 0 ? '-' : ''}${amount ~/ 100000000}'
        '${fraction.isEmpty ? '' : '.$fraction'}';
  }

  static bool looksLikeAddress(String text) => RegExp(
          r'^(?:u1|utest1|uregtest1|zs1|ztestsapling1|tex1|textest1|t1|t3|tm|t2)[a-zA-Z0-9]{20,}$')
      .hasMatch(text.trim());

  /// Reading these never changes a payment, so a draft survives them.
  static const informational = {
    WalletCommand.balance,
    WalletCommand.pools,
    WalletCommand.privacy,
    WalletCommand.memos,
    WalletCommand.help,
  };

  /// Whatever a one-line swap request already says. Amounts are exact ZEC only;
  /// the token and network are returned as typed and resolved by the swap flow.
  static WalletRequest parseSwap(String text) {
    var body = text
        .trim()
        .replaceFirst(RegExp(r'^/'), '')
        .replaceFirst(
            RegExp(r'^.*?\b(?:swap|convert|exchange)\b\s*',
                caseSensitive: false),
            '')
        .trim();
    String? token;
    String? network;
    final place = RegExp(
            r'(?:\s+(?:on|via)\s+|\s*\()([A-Za-z][A-Za-z0-9 ]{1,24}?)\)?\s*$',
            caseSensitive: false)
        .firstMatch(body);
    if (place != null) {
      network = place.group(1)!.trim();
      body = body.substring(0, place.start).trim();
    }
    const symbol = r'\$?[A-Za-z][A-Za-z0-9.]{0,11}';
    final target = RegExp(
            '(?:^|\\s+)(?:to|into|for)\\s+($symbol)(?:\\s+([A-Za-z][A-Za-z0-9]{1,15}))?\\s*\$',
            caseSensitive: false)
        .firstMatch(body);
    if (target != null) {
      token = target.group(1);
      network ??= target.group(2);
      body = body.substring(0, target.start).trim();
    } else if (RegExp('^$symbol\$').hasMatch(body) &&
        !RegExp(r'^(?:zec|zcash)$', caseSensitive: false).hasMatch(body)) {
      token = body;
      body = '';
    }
    if (RegExp(r'^(?:(?:my|some)\s+)?(?:zec|zcash)$', caseSensitive: false)
        .hasMatch(body)) {
      body = '';
    }
    final amount = body.isEmpty ? null : parseZatoshis(body);
    return WalletRequest(WalletCommand.swap,
        zatoshis: amount,
        token: token?.toUpperCase(),
        network: network,
        unreadAmount: body.isNotEmpty && amount == null);
  }

  void cancel() => pending = null;

  String get hint {
    final p = pending;
    if (p == null) return 'What would you like to do?';
    if (p.recipient == null) return 'Paste an address or type a contact';
    return 'Amount in ZEC';
  }

  ConversationReply accept(String text) {
    final input = text.trim();
    final cmd = command(input);
    if (cmd == WalletCommand.cancel) {
      cancel();
      return const ConversationReply(
          prompt: 'Cancelled. What would you like to do next?');
    }
    if (cmd != WalletCommand.unknown) {
      if (informational.contains(cmd)) {
        return ConversationReply(request: WalletRequest(cmd));
      }
      cancel();
      if (cmd == WalletCommand.swap) {
        // The swap flow collects what is missing and lets any field be retyped.
        return ConversationReply(request: parseSwap(input));
      }
      if (cmd != WalletCommand.send) {
        return ConversationReply(request: WalletRequest(cmd));
      }
      String body = input.replaceFirst(RegExp(r'^/'), '');
      String? memo;
      final memoMatch =
          RegExp(r'\s+memo\s*:\s*(.*)$', caseSensitive: false).firstMatch(body);
      if (memoMatch != null) {
        memo = memoMatch.group(1);
        body = body.substring(0, memoMatch.start);
      }
      String? recipient;
      String? unknownName;
      var nameMatches = 0;
      final target = RegExp(r'\s+(?:to|into)\s+(\S+)\s*$', caseSensitive: false)
          .firstMatch(body);
      if (target != null && looksLikeAddress(target.group(1)!)) {
        recipient = target.group(1)!;
        body = body.substring(0, target.start);
      } else {
        // "send 0.5 to Alice Smith": a contact name may have several words.
        final named =
            RegExp(r'\s+(?:to|into)\s+(.+?)\s*$', caseSensitive: false)
                .firstMatch(body);
        if (named != null) {
          final name = named.group(1)!;
          final found = contactsNamed(name);
          if (found.length == 1) {
            recipient = found.single.address;
          } else {
            unknownName = name;
            nameMatches = found.length;
          }
          body = body.substring(0, named.start);
        }
      }
      body = body
          .replaceFirst(
              RegExp(r'^.*?\b(?:send|transfer|pay)\b\s*', caseSensitive: false),
              '')
          .trim();
      String? amountProblem;
      final amount =
          body.isEmpty ? null : _amount(body, (m) => amountProblem = m);
      pending = WalletRequest(cmd, recipient: recipient, memo: memo);
      if (amount != null) pending = pending!.withAmount(amount);
      if (unknownName != null) {
        return ConversationReply(
            prompt: _unknownContact(unknownName, nameMatches));
      }
      if (body.isNotEmpty && amount == null) {
        return ConversationReply(prompt: amountProblem ?? _amountHelp);
      }
    } else if (pending != null) {
      var p = pending!;
      final named = contactsNamed(input);
      if (looksLikeAddress(input)) {
        // A pasted address replaces the recipient, so a wrong one is fixable.
        p = p.withFields(recipient: input);
      } else if (named.length == 1) {
        // A contact's name, typed or tapped, stands for its saved address.
        p = p.withFields(recipient: named.single.address);
      } else if (named.length > 1) {
        return ConversationReply(prompt: _unknownContact(input, named.length));
      } else {
        String? amountProblem;
        final amount = _amount(input, (m) => amountProblem = m);
        if (amount != null) {
          p = p.withAmount(amount);
        } else if (amountProblem != null) {
          return ConversationReply(prompt: amountProblem);
        } else {
          return ConversationReply(
              prompt: '${_prompt(p)} You can also type cancel.');
        }
      }
      pending = p;
    } else {
      if (looksLikeAddress(input)) {
        pending = WalletRequest(WalletCommand.send, recipient: input);
      } else {
        return const ConversationReply(
            prompt:
                'Try send, receive, swap, balance, or history. I’ll guide you through each step.');
      }
    }
    final p = pending!;
    if (!p.hasAmount || p.recipient == null) {
      return ConversationReply(prompt: _prompt(p));
    }
    pending = null;
    return ConversationReply(request: p);
  }

  String _prompt(WalletRequest p) => p.recipient == null
      ? 'Who would you like to send to? Paste their Zcash address or type a contact’s name.'
      : 'How much would you like to send? Type ZEC or dollars, like 0.01 or \$5.';

  static const _amountHelp =
      'Enter an amount in ZEC (up to 8 decimals, like 0.5) or dollars (like \$5).';
}
