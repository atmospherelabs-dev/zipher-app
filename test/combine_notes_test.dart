import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:zipher/pages/accounts/combine_notes.dart';
import 'package:zipher/services/wallet_service.dart';
import 'package:zipher/zipher_theme.dart';

class _Wallet {
  _Wallet({this.merges = 2, this.outcomes = const [], this.fee = 390000});
  final int merges;
  final int? fee;
  final feeLimits = <int>[];
  final List<SendOutcome> outcomes;
  bool authorized = true;
  int proposed = 0;
  int confirmed = 0;

  CombineNotesActions get actions => CombineNotesActions(
        plan: () async => CombinePlan(
            notes: 157,
            merges: merges,
            notesAfter: 157 - 77 * merges,
            totalFee: 390000 * merges),
        authorize: (_) async => authorized,
        propose: (maxFee) async {
          proposed++;
          feeLimits.add(maxFee);
          return fee;
        },
        confirm: () async {
          final i = confirmed++;
          return i < outcomes.length
              ? outcomes[i]
              : SendOutcome('tx$i', SendBroadcast.accepted);
        },
      );
}

Future<void> _open(WidgetTester tester, _Wallet wallet) async {
  await tester.pumpWidget(MaterialApp(
      home: Scaffold(
          body: SingleChildScrollView(
              child: CombineNotesSheet(actions: wallet.actions)))));
  await tester.pump();
}

Future<void> _combine(WidgetTester tester) async {
  await tester.tap(find.widgetWithText(ZipherButton, 'Combine notes'));
  await tester.pump();
  await tester.pump(const Duration(seconds: 1));
}

void main() {
  test('recognises the engine refusal and nothing else', () {
    expect(
        isTooManyNotesError('This payment needs 120 notes, too many small '
            'notes for one transaction.'),
        isTrue);
    expect(isTooManyNotesError('InsufficientFunds'), isFalse);
  });

  testWidgets('shows the notes, transactions and fee before anything is signed',
      (tester) async {
    final wallet = _Wallet();
    await _open(tester, wallet);
    expect(find.text('157 → 3'), findsOneWidget);
    expect(find.text('2'), findsOneWidget);
    expect(find.textContaining('0.0078'), findsOneWidget);
    expect(wallet.proposed, 0);
  });

  testWidgets('runs every merge after one approval', (tester) async {
    final wallet = _Wallet();
    await _open(tester, wallet);
    await _combine(tester);
    expect(wallet.confirmed, 2);
    // Each merge may only spend what is left of the approved total.
    expect(wallet.feeLimits, [780000, 390000]);
    expect(find.text('Notes combined'), findsOneWidget);
    expect(find.textContaining('2 transactions sent'), findsOneWidget);
  });

  testWidgets('a refused approval signs nothing', (tester) async {
    final wallet = _Wallet()..authorized = false;
    await _open(tester, wallet);
    await _combine(tester);
    expect(wallet.proposed, 0);
    expect(find.text('Combine notes'), findsWidgets);
  });

  testWidgets('stops at the first merge the network does not accept',
      (tester) async {
    final wallet = _Wallet(merges: 3, outcomes: const [
      SendOutcome('a', SendBroadcast.accepted),
      SendOutcome('b', SendBroadcast.unreachable),
    ]);
    await _open(tester, wallet);
    await _combine(tester);
    expect(wallet.confirmed, 2);
    expect(find.text('Combining stopped'), findsOneWidget);
    expect(find.textContaining('1 of 3 transactions sent'), findsOneWidget);
    expect(find.textContaining('keeps retrying'), findsOneWidget);
  });

  testWidgets('never pays more than the approved total', (tester) async {
    final wallet = _Wallet(fee: 390001 * 2);
    await _open(tester, wallet);
    await _combine(tester);
    expect(wallet.confirmed, 0);
    expect(find.textContaining('fee went up'), findsOneWidget);
  });

  testWidgets('does not claim success when no merge was possible',
      (tester) async {
    final wallet = _Wallet(fee: null);
    await _open(tester, wallet);
    await _combine(tester);
    expect(wallet.confirmed, 0);
    expect(find.text('Combining stopped'), findsOneWidget);
    expect(find.text('Notes combined'), findsNothing);
  });

  testWidgets('says so when there is nothing to combine', (tester) async {
    await _open(tester, _Wallet(merges: 0));
    expect(find.text('Nothing to combine'), findsOneWidget);
  });
}
