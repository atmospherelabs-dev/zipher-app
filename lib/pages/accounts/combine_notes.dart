import 'package:flutter/material.dart';
import 'package:gap/gap.dart';

import '../../accounts.dart';
import '../../coin/coins.dart';
import '../../services/app_log.dart';
import '../../services/wallet_service.dart';
import '../../store2.dart';
import '../../zipher_theme.dart';
import '../utils.dart';

/// Send suggests combining above this many notes. One payment can spend about
/// 78 before nodes refuse to relay it.
const combineNotesPromptAt = 50;

/// The engine refused a payment because it would spend too many notes.
/// Matches `TOO_MANY_NOTES` in `rust/crates/engine/src/tx_size.rs`.
bool isTooManyNotesError(String message) =>
    message.contains('too many small notes');

/// The wallet calls the sheet makes. Tests replace them.
class CombineNotesActions {
  const CombineNotesActions({
    required this.plan,
    required this.authorize,
    required this.propose,
    required this.confirm,
  });

  final Future<CombinePlan> Function() plan;
  final Future<bool> Function(BuildContext context) authorize;

  /// Reviews the next merge for at most this fee and returns what it costs, or
  /// null when none is left.
  final Future<int?> Function(int maxFee) propose;

  /// Signs and broadcasts the merge [propose] left pending.
  final Future<SendOutcome> Function() confirm;

  /// Bound to the wallet that is open now: switching wallets or networks
  /// stops the remaining merges instead of applying them to another wallet.
  factory CombineNotesActions.wallet() {
    final wallet = WalletService.instance;
    final walletId = wallet.activeWalletId;
    final testnet = isTestnet;
    void check() {
      if (wallet.activeWalletId != walletId || isTestnet != testnet) {
        throw StateError('The wallet changed. Start again.');
      }
    }

    return CombineNotesActions(
      plan: wallet.combinePlan,
      authorize: (context) => requireSigningAuthorization(context,
          actionSummary: 'Combine notes in this wallet'),
      propose: (maxFee) {
        check();
        return wallet.proposeCombine(maxFee);
      },
      confirm: () {
        check();
        return wallet.confirmSendDetailed(
          expectedRevision: wallet.proposalRevision,
          expectedWalletId: walletId,
          expectedTestnet: testnet,
        );
      },
    );
  }
}

Future<void> showCombineNotes(BuildContext context) => showModalBottomSheet(
      context: context,
      isScrollControlled: true,
      // Closing mid-run would hide merges that are still being signed.
      isDismissible: false,
      enableDrag: false,
      backgroundColor: Colors.transparent,
      builder: (_) => SingleChildScrollView(
        child: CombineNotesSheet(actions: CombineNotesActions.wallet()),
      ),
    );

enum _Stage { loading, review, nothing, running, done, stopped }

class CombineNotesSheet extends StatefulWidget {
  const CombineNotesSheet({super.key, required this.actions});
  final CombineNotesActions actions;

  @override
  State<CombineNotesSheet> createState() => _CombineNotesSheetState();
}

class _CombineNotesSheetState extends State<CombineNotesSheet> {
  _Stage _stage = _Stage.loading;
  CombinePlan? _plan;
  int _sent = 0;
  String _message = '';

  @override
  void initState() {
    super.initState();
    _load();
  }

  void _set(VoidCallback change) {
    if (mounted) setState(change);
  }

  Future<void> _load() async {
    try {
      final plan = await widget.actions.plan();
      _set(() {
        _plan = plan;
        _stage = plan.merges == 0 ? _Stage.nothing : _Stage.review;
      });
    } catch (e) {
      _stop(e);
    }
  }

  void _stop(Object error) {
    AppLog.instance.event('combine', 'stopped');
    final first = error
        .toString()
        .replaceFirst(RegExp(r'^(Exception|AnyhowException|Bad state):\s*'), '')
        .split('\n')
        .first
        .split('Stack backtrace')
        .first
        .trim();
    _set(() {
      _message = error is SendUncertainException
          ? 'The wallet stopped while sending. Check your activity before '
              'trying again.'
          : first.length > 160
              ? '${first.substring(0, 160)}…'
              : first;
      _stage = _Stage.stopped;
    });
  }

  Future<void> _run() async {
    final plan = _plan!;
    try {
      if (!await widget.actions.authorize(context)) return;
      _set(() => _stage = _Stage.running);
      // The user approved one total for every merge.
      var feeLeft = plan.totalFee;
      for (var i = 0; i < plan.merges; i++) {
        final fee = await widget.actions.propose(feeLeft);
        if (fee == null) break;
        feeLeft -= fee;
        if (feeLeft < 0) {
          throw StateError('The network fee went up. Review again to go on.');
        }
        final outcome = await widget.actions.confirm();
        if (!outcome.accepted) {
          throw StateError(outcome.resubmits
              ? 'The network has not accepted this transaction yet. Zipher '
                  'keeps retrying it, and its notes return if it expires.'
              : 'The network did not accept this transaction. Its notes '
                  'return when it expires.');
        }
        _set(() => _sent++);
      }
      if (_sent == 0) {
        throw StateError('The network fee or your notes changed. Review again '
            'to go on.');
      }
      _set(() => _stage = _Stage.done);
    } catch (e) {
      _stop(e);
    }
    if (_sent > 0) {
      try {
        boostSyncPolling();
        await aa.updateBalance();
        await aa.updateTransactions();
      } catch (_) {
        // The next sync refreshes both.
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final bottomPad = MediaQuery.of(context).viewPadding.bottom;
    return PopScope(
      canPop: _stage != _Stage.running,
      child: Container(
        width: double.infinity,
        decoration: BoxDecoration(
          color: ZipherColors.surface,
          borderRadius: const BorderRadius.vertical(top: Radius.circular(24)),
          border: Border(
            top: BorderSide(color: ZipherColors.border, width: 0.5),
          ),
        ),
        padding: EdgeInsets.fromLTRB(24, 28, 24, 16 + bottomPad),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: _content(),
        ),
      ),
    );
  }

  List<Widget> _content() {
    final plan = _plan;
    switch (_stage) {
      case _Stage.loading:
        return [
          _title('Combine notes'),
          const Gap(32),
          _spinner(),
          const Gap(32)
        ];
      case _Stage.nothing:
        return [
          _title('Nothing to combine'),
          _body('This wallet has too few small notes for combining to help. '
              'Notes that are still confirming are not counted.'),
          const Gap(24),
          _close(),
        ];
      case _Stage.review:
        return [
          _title('Combine notes'),
          _body('Your balance is made of many small notes, and one payment can '
              'only spend about 78 of them. Combining sends them back to your '
              'own wallet as fewer, larger notes.'),
          const Gap(20),
          _row('Notes', '${plan!.notes} → ${plan.notesAfter}'),
          _row('Transactions', '${plan.merges}'),
          _row('Network fee', '${amountToString2(plan.totalFee)} ZEC'),
          const Gap(12),
          _body('Combined funds are unavailable until they confirm. Amounts '
              'stay private, but anyone can see how many notes each '
              'transaction combines.'),
          const Gap(24),
          ZipherButton(
            label: 'Combine notes',
            icon: Icons.call_merge_rounded,
            onPressed: _run,
          ),
          const Gap(8),
          _close(label: 'Cancel'),
        ];
      case _Stage.running:
        return [
          _title('Combining notes'),
          const Gap(28),
          _spinner(),
          const Gap(16),
          _body('Transaction ${(_sent + 1).clamp(1, plan!.merges)} of '
              '${plan.merges}. This can take a few minutes. Keep Zipher open.'),
          const Gap(28),
        ];
      case _Stage.done:
        return [
          _title('Notes combined'),
          _body(_sent == 1
              ? '1 transaction sent. The funds are spendable once it confirms.'
              : '$_sent transactions sent. The funds are spendable once they '
                  'confirm.'),
          const Gap(24),
          _close(label: 'Done'),
        ];
      case _Stage.stopped:
        return [
          _title('Combining stopped'),
          _body([
            if (_sent > 0) '$_sent of ${plan!.merges} transactions sent.',
            _message,
          ].join(' ')),
          const Gap(24),
          _close(),
        ];
    }
  }

  Widget _title(String text) => Text(text,
      style: TextStyle(
        fontSize: 18,
        fontWeight: FontWeight.w600,
        color: ZipherColors.text90,
      ));

  Widget _body(String text) => Padding(
        padding: const EdgeInsets.only(top: 12),
        child: Text(text,
            textAlign: TextAlign.center,
            style: TextStyle(
                fontSize: 13, height: 1.4, color: ZipherColors.text60)),
      );

  Widget _spinner() => SizedBox(
        width: 28,
        height: 28,
        child:
            CircularProgressIndicator(color: ZipherColors.cyan, strokeWidth: 2),
      );

  Widget _row(String label, String value) => Padding(
        padding: const EdgeInsets.symmetric(vertical: 8),
        child: Row(
          children: [
            Text(label,
                style: TextStyle(fontSize: 13, color: ZipherColors.text40)),
            const Spacer(),
            Text(value,
                style: TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w500,
                    color: ZipherColors.text90)),
          ],
        ),
      );

  Widget _close({String label = 'Close'}) => ZipherButton(
        label: label,
        kind: ZipherButtonKind.secondary,
        onPressed: () => Navigator.of(context).pop(),
      );
}

/// Shown in Send when the wallet holds many small notes.
class CombineNotesPrompt extends StatelessWidget {
  const CombineNotesPrompt(
      {super.key, required this.notes, required this.onPressed});
  final int notes;
  final VoidCallback onPressed;

  @override
  Widget build(BuildContext context) {
    return Container(
      width: double.infinity,
      padding: const EdgeInsets.fromLTRB(14, 10, 10, 10),
      decoration: BoxDecoration(
        color: ZipherColors.warm.withValues(alpha: 0.08),
        borderRadius: BorderRadius.circular(ZipherRadius.md),
      ),
      child: Row(
        children: [
          Expanded(
            child: Text(
              'This wallet holds $notes notes. Combine them so larger '
              'payments go through.',
              style: TextStyle(
                  fontSize: 12, height: 1.35, color: ZipherColors.text90),
            ),
          ),
          const Gap(10),
          ZipherButton(
            label: 'Combine',
            kind: ZipherButtonKind.tinted,
            size: ZipherButtonSize.small,
            onPressed: onPressed,
          ),
        ],
      ),
    );
  }
}
