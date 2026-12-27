import '../../coin/coins.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_form_builder/flutter_form_builder.dart';
import 'package:gap/gap.dart';
import 'package:go_router/go_router.dart';

import '../../accounts.dart';
import '../../appsettings.dart';
import '../../generated/intl/messages.dart';
import '../../router.dart' show InvoicePayArgs;
import '../../pages/frost/frost_sign_coordinator.dart';
import '../../services/cipherpay_client.dart';
import '../../services/wallet_service.dart';
import '../../services/zip321.dart';
import '../../store2.dart';
import '../../zipher_theme.dart';
import '../scan.dart';
import '../utils.dart';
import 'combine_notes.dart';

class SendContext {
  final String address;
  final int pools;
  final Amount amount;
  final MemoData? memo;

  /// Filled from a payment link another app handed to Zipher. Any app can
  /// register or rewrite `zcash:` links, so the user is told to check it.
  final bool fromExternalLink;
  SendContext(this.address, this.pools, this.amount, this.memo,
      {this.fromExternalLink = false});

  /// Builds a send from a ZIP 321 request with exactly one payment.
  ///
  /// Throws [Zip321Exception] if the request is invalid or asks for more
  /// than one payment, so nothing is dropped without the user knowing.
  static SendContext fromZip321(String puri, {bool fromExternalLink = false}) {
    final payments = parseZip321(puri);
    if (payments.length != 1) {
      throw const Zip321Exception(
          'This payment request has several recipients. Zipher can only '
          'send to one recipient at a time.');
    }
    final p = payments.single;
    return SendContext(p.address, 7, Amount(p.amountZat, false),
        MemoData(false, '', p.memo),
        fromExternalLink: fromExternalLink);
  }

  @override
  String toString() {
    return 'SendContext($address, $pools, ${amount.value}, ${memo?.memo})';
  }

  static SendContext? instance;
}

class QuickSendPage extends StatefulWidget {
  final SendContext? sendContext;
  final bool custom;
  final bool single;
  QuickSendPage({this.sendContext, this.custom = false, this.single = true});

  @override
  State<StatefulWidget> createState() => _QuickSendState();
}

class _QuickSendState extends State<QuickSendPage> with WithLoadingAnimation {
  late final s = S.of(context);
  late final t = Theme.of(context);
  final formKey = GlobalKey<FormBuilderState>();

  final _addressController = TextEditingController();
  final _amountController = TextEditingController();
  final _memoController = TextEditingController();

  String _address = '';
  int _amountZat = 0;
  bool _deductFee = false;
  String _memoText = '';
  bool _balanceVisible = true;
  int _noteCount = 0;
  int get _spendable => aa.poolBalances.shielded;
  int get _pendingShielded {
    final pending = aa.poolBalances.totalShielded - aa.poolBalances.shielded;
    return pending > 0 ? pending : 0;
  }

  bool get _isTransparentAddress =>
      _address.startsWith('t1') || _address.startsWith('t3');

  bool get _hasUnshieldedFunds => aa.poolBalances.transparent > 0;

  @override
  void initState() {
    super.initState();
    _memoText = appSettings.memo;
    if (_memoText.isNotEmpty) _memoController.text = _memoText;
    _didUpdateSendContext(widget.sendContext);
    _loadNoteCount();
  }

  /// Only decides whether to suggest combining, so a failure stays silent.
  Future<void> _loadNoteCount() async {
    try {
      final wallet = WalletService.instance;
      // Shared wallets sign with co-signers, which combining does not support.
      final count = await wallet.isActiveFrostWallet()
          ? 0
          : await wallet.spendableNoteCount();
      if (mounted) setState(() => _noteCount = count);
    } catch (_) {}
  }

  Future<void> _combineNotes() async {
    await showCombineNotes(context);
    await _loadNoteCount();
  }

  @override
  void dispose() {
    _addressController.dispose();
    _amountController.dispose();
    _memoController.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      backgroundColor: ZipherColors.bg,
      appBar: AppBar(
        backgroundColor: ZipherColors.bg,
        elevation: 0,
        title: Text(
          'Send',
          style: ZipherType.headline,
        ),
        centerTitle: true,
        leading: IconButton(
          icon: Icon(Icons.arrow_back_ios_new_rounded, size: 20, color: ZipherColors.text90),
          onPressed: () => GoRouter.of(context).pop(),
        ),
        actions: [
          IconButton(
            onPressed: () => setState(() => _balanceVisible = !_balanceVisible),
            icon: Icon(
              _balanceVisible
                  ? Icons.visibility_outlined
                  : Icons.visibility_off_outlined,
              size: 20,
              color: ZipherColors.text40,
            ),
          ),
        ],
      ),
      body: wrapWithLoading(
        Column(
          children: [
            Expanded(
              child: GestureDetector(
                onTap: () => FocusScope.of(context).unfocus(),
                child: SingleChildScrollView(
                  padding: const EdgeInsets.symmetric(horizontal: 20),
                  child: FormBuilder(
                    key: formKey,
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        _buildBalanceHero(),
                        if (_noteCount > combineNotesPromptAt) ...[
                          const Gap(20),
                          CombineNotesPrompt(
                              notes: _noteCount, onPressed: _combineNotes),
                        ],
                        const Gap(28),
                        _buildAmount(),
                        const Gap(20),
                        _buildSendTo(),
                        const Gap(20),
                        if (!_isTransparentAddress) _buildMessage(),
                        if (_isTransparentAddress) ...[
                          Row(
                            children: [
                              Icon(Icons.info_outline_rounded,
                                  size: 13, color: ZipherColors.text20),
                              const Gap(6),
                              Text(
                                'Transparent addresses don\'t support memos',
                                style: TextStyle(
                                  fontSize: 12,
                                  color: ZipherColors.text20,
                                ),
                              ),
                            ],
                          ),
                        ],
                        const Gap(32),
                      ],
                    ),
                  ),
                ),
              ),
            ),
            _buildSendButton(),
          ],
        ),
      ),
    );
  }

  Widget _buildBalanceHero() {
    return Center(
      child: Column(
        children: [
          const Gap(4),
          _balanceVisible
              ? Row(
                  mainAxisSize: MainAxisSize.min,
                  crossAxisAlignment: CrossAxisAlignment.center,
                  children: [
                    Container(
                      width: 32,
                      height: 32,
                      decoration: BoxDecoration(
                        color: ZipherColors.cardBgElevated,
                        shape: BoxShape.circle,
                      ),
                      child: Center(
                        child: Image.asset('assets/zcash_logo.png',
                            width: 22, height: 22, fit: BoxFit.contain),
                      ),
                    ),
                    const Gap(8),
                    Text(
                      amountToString2(_spendable),
                      style: const TextStyle(
                        fontSize: 36,
                        fontWeight: FontWeight.w700,
                        color: ZipherColors.textPrimary,
                        letterSpacing: -1,
                      ),
                    ),
                  ],
                )
              : Text(
                  '••••••',
                  style: TextStyle(
                    fontSize: 36,
                    fontWeight: FontWeight.w700,
                    color: ZipherColors.text60,
                    letterSpacing: 4,
                  ),
                  textAlign: TextAlign.center,
                ),
          const Gap(6),
          Text(
            'Spendable:  ${amountToString2(_spendable)} ZEC',
            style: TextStyle(fontSize: 13, color: ZipherColors.text40),
          ),
          if (_pendingShielded > 0) ...[
            const Gap(4),
            Text(
              '${amountToString2(_pendingShielded)} ZEC confirming',
              style: TextStyle(fontSize: 12, color: ZipherColors.warm),
            ),
          ],
          if (_hasUnshieldedFunds) ...[
            const Gap(8),
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 6),
              decoration: BoxDecoration(
                color: ZipherColors.warm.withValues(alpha: 0.08),
                borderRadius: BorderRadius.circular(ZipherRadius.sm),
              ),
              child: Row(
                mainAxisSize: MainAxisSize.min,
                children: [
                  Icon(Icons.shield_outlined,
                      size: 13, color: ZipherColors.warm),
                  const Gap(6),
                  Text(
                    '${amountToString2(aa.poolBalances.transparent)} ZEC needs shielding',
                    style: TextStyle(
                      fontSize: 11,
                      color: ZipherColors.warm.withValues(alpha: 0.8),
                    ),
                  ),
                ],
              ),
            ),
          ],
        ],
      ),
    );
  }

  Widget _buildSendTo() {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text('Send to',
            style: TextStyle(
                fontSize: 14,
                fontWeight: FontWeight.w500,
                color: ZipherColors.text40)),
        const Gap(8),
        if (widget.sendContext?.fromExternalLink == true) ...[
          _buildExternalLinkNotice(),
          const Gap(8),
        ],
        Container(
          constraints: const BoxConstraints(minHeight: 52),
          decoration: BoxDecoration(
            color: ZipherColors.cardBg,
            borderRadius: BorderRadius.circular(ZipherRadius.card),
          ),
          child: Row(
            children: [
              Expanded(
                child: TextField(
                  key: const Key('quickSendAddress'),
                  controller: _addressController,
                  // Show the whole address: a lookalike with the same first
                  // and last characters must not pass as the expected one.
                  minLines: 1,
                  maxLines: null,
                  keyboardType: TextInputType.text,
                  textInputAction: TextInputAction.done,
                  inputFormatters: [
                    FilteringTextInputFormatter.singleLineFormatter,
                  ],
                  autocorrect: false,
                  enableSuggestions: false,
                  style: TextStyle(fontSize: 14, color: ZipherColors.text90),
                  decoration: InputDecoration(
                    hintText: 'Zcash address',
                    hintStyle:
                        TextStyle(fontSize: 14, color: ZipherColors.text20),
                    filled: false,
                    border: InputBorder.none,
                    contentPadding: const EdgeInsets.symmetric(
                        horizontal: 16, vertical: 14),
                  ),
                  onChanged: (v) => setState(() => _address = v.trim()),
                ),
              ),
              GestureDetector(
                onTap: () async {
                  final text = await scanQRCode(
                    context,
                    validator: (code) {
                      if (CipherPayClient.extractInvoiceRef(code ?? '', testnet: isTestnet) !=
                          null) {
                        return null;
                      }
                      return composeOr(
                        [addressValidator, paymentURIValidator],
                      )(code);
                    },
                  );
                  if (text.isEmpty) return;
                  final invoiceRef = CipherPayClient.extractInvoiceRef(text, testnet: isTestnet);
                  if (invoiceRef != null) {
                    if (!context.mounted) return;
                    GoRouter.of(context).push(
                      '/invoice/pay',
                      extra: InvoicePayArgs(invoiceRef: invoiceRef),
                    );
                    return;
                  }
                  if (isZcashPaymentUri(text)) {
                    try {
                      _didUpdateSendContext(SendContext.fromZip321(text));
                      setState(() {});
                    } on Zip321Exception catch (e) {
                      _showError(e.message);
                    }
                  } else {
                    _addressController.text = text;
                    setState(() => _address = text.trim());
                  }
                },
                child: Padding(
                  padding: const EdgeInsets.all(ZipherSpacing.sm),
                  child: Icon(Icons.qr_code_rounded,
                      size: 20, color: ZipherColors.text40),
                ),
              ),
              const Gap(4),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildExternalLinkNotice() {
    return Container(
      key: const Key('externalLinkNotice'),
      width: double.infinity,
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
      decoration: BoxDecoration(
        color: ZipherColors.warm.withValues(alpha: 0.08),
        borderRadius: BorderRadius.circular(ZipherRadius.md),
      ),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Icon(Icons.link_rounded, size: 16, color: ZipherColors.warm),
          const Gap(8),
          Expanded(
            child: Text(
              'Filled in from a payment link opened in another app. Check the '
              'whole address with the recipient before you send.',
              style: TextStyle(fontSize: 12, color: ZipherColors.text90),
            ),
          ),
        ],
      ),
    );
  }

  Widget _buildAmount() {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Row(
          children: [
            Text('Amount',
                style: TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w500,
                    color: ZipherColors.text40)),
            const Spacer(),
            ZipherButton(
              label: 'Max',
              kind: ZipherButtonKind.tinted,
              size: ZipherButtonSize.small,
              onPressed: () {
                setState(() {
                  _amountZat = _spendable;
                  _deductFee = true;
                  _amountController.text = amountToString2(_spendable);
                });
              },
            ),
          ],
        ),
        const Gap(8),
        Container(
          height: 56,
          decoration: BoxDecoration(
            color: ZipherColors.cardBg,
            borderRadius: BorderRadius.circular(ZipherRadius.card),
          ),
          child: TextField(
            controller: _amountController,
            keyboardType: const TextInputType.numberWithOptions(decimal: true),
            style: TextStyle(
                fontSize: 18,
                fontWeight: FontWeight.w600,
                color: ZipherColors.text90),
            decoration: InputDecoration(
              hintText: '0.00',
              hintStyle: TextStyle(
                  fontSize: 18,
                  fontWeight: FontWeight.w600,
                  color: ZipherColors.text20),
              suffixText: 'ZEC',
              suffixStyle: TextStyle(
                  fontSize: 14,
                  fontWeight: FontWeight.w500,
                  color: ZipherColors.text20),
              filled: false,
              border: InputBorder.none,
              contentPadding:
                  const EdgeInsets.symmetric(horizontal: 16, vertical: 16),
            ),
            onChanged: (v) {
              try {
                _amountZat = v.isEmpty ? 0 : stringToAmount(v);
              } on FormatException {}
              setState(() {});
            },
          ),
        ),
        if (_amountZat > 0 && marketPrice.price != null)
          Padding(
            padding: const EdgeInsets.only(top: 6, left: 4),
            child: Text(
              '\$${(_amountZat / ZECUNIT * marketPrice.price!).toStringAsFixed(2)} USD',
              style: TextStyle(fontSize: 12, color: ZipherColors.text20),
            ),
          ),
      ],
    );
  }

  Widget _buildMessage() {
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text('Message',
            style: TextStyle(
                fontSize: 14,
                fontWeight: FontWeight.w500,
                color: ZipherColors.text40)),
        const Gap(8),
        Container(
          decoration: BoxDecoration(
            color: ZipherColors.cardBg,
            borderRadius: BorderRadius.circular(ZipherRadius.card),
          ),
          child: TextField(
            controller: _memoController,
            maxLines: 4,
            maxLength: 512,
            style: TextStyle(fontSize: 14, color: ZipherColors.text90),
            decoration: InputDecoration(
              hintText: 'Write encrypted message here...',
              hintStyle: TextStyle(fontSize: 14, color: ZipherColors.text40),
              filled: false,
              border: InputBorder.none,
              contentPadding: const EdgeInsets.fromLTRB(16, 14, 16, 4),
              counterText: '',
            ),
            onChanged: (v) => setState(() => _memoText = v),
          ),
        ),
      ],
    );
  }

  Widget _buildSendButton() {
    return SafeArea(
      child: Padding(
        padding: const EdgeInsets.fromLTRB(20, 8, 20, 12),
        child: SizedBox(
          width: double.infinity,
          child: ZipherWidgets.gradientButton(
            label: 'Send',
            icon: Icons.send_rounded,
            onPressed: _send,
          ),
        ),
      ),
    );
  }

  void _didUpdateSendContext(SendContext? sendContext) {
    if (sendContext == null) return;
    _address = sendContext.address;
    _amountZat = sendContext.amount.value;
    _deductFee = sendContext.amount.deductFee;
    final memo = sendContext.memo;
    if (memo != null) {
      _memoText = memo.memo;
      _memoController.text = _memoText;
    }
    _addressController.text = _address;
    _amountController.text = _amountZat > 0 ? amountToString2(_amountZat) : '';
  }

  void _send() async {
    final addr = _addressController.text.trim();
    if (addr.isEmpty) {
      _showError('Enter a recipient address');
      return;
    }
    if (_amountZat <= 0) {
      _showError('Enter a valid amount');
      return;
    }
    if (_amountZat > _spendable) {
      _showError(_notEnoughSpendableMessage(_amountZat));
      return;
    }

    final validation = await WalletService.instance.validateAddress(addr);
    if (!validation.isValid) {
      _showError('Invalid Zcash address');
      return;
    }

    _showConfirmationSheet(addr);
  }

  void _showConfirmationSheet(String addr) {
    final isTransparent = addr.startsWith('t1') || addr.startsWith('t3');
    final memo =
        isTransparent ? null : (_memoText.isNotEmpty ? _memoText : null);

    showModalBottomSheet(
      context: context,
      isScrollControlled: true,
      backgroundColor: Colors.transparent,
      // Scrolls, so a long full address cannot push the buttons off screen.
      builder: (_) => SingleChildScrollView(
        child: _ConfirmSendSheet(
          address: addr,
          enteredAmount: _amountZat,
          spendable: _spendable,
          isMax: _deductFee,
          isTransparent: isTransparent,
          memo: memo,
          onConfirmed: _executeConfirmedSend,
          onCombine: _combineNotes,
        ),
      ),
    );
  }

  Future<void> _executeConfirmedSend(
      ({int revision, String walletId, bool testnet}) review) async {
    if (mounted) {
      if (await WalletService.instance.isActiveFrostWallet()) {
        GoRouter.of(context).push(
          '/frost/sign',
          extra: FrostSignCoordinatorArgs(
            destination: _addressController.text.trim(),
            zatoshis: _amountZat,
            memoPreview: _memoText.isNotEmpty ? _memoText : null,
          ),
        );
      } else {
        GoRouter.of(context).go('/account/submit_tx', extra: review);
      }
    }
  }

  String _notEnoughSpendableMessage(int requestedZat) {
    if (_pendingShielded > 0 && requestedZat <= aa.poolBalances.totalShielded) {
      return '${amountToString2(_pendingShielded)} ZEC is still confirming. '
          'You can send it once sync and confirmations finish.';
    }
    if (_hasUnshieldedFunds && _spendable == 0) {
      return 'Your ZEC needs shielding before you can send it. '
          'Use the Shield button on the home screen.';
    }
    return s.notEnoughBalance;
  }

  void _showError(String msg) {
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        content: Row(
          children: [
            Icon(Icons.error_outline_rounded,
                size: 16, color: ZipherColors.red.withValues(alpha: 0.8)),
            const SizedBox(width: 10),
            Expanded(
              child: Text(msg,
                  style: TextStyle(fontSize: 13, color: ZipherColors.text90)),
            ),
          ],
        ),
        backgroundColor: ZipherColors.surface,
        behavior: SnackBarBehavior.floating,
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(ZipherRadius.md),
          side: BorderSide(color: ZipherColors.red.withValues(alpha: 0.15)),
        ),
        duration: const Duration(seconds: 3),
      ),
    );
  }
}

/// Confirmation bottom sheet — calculates the fee and shows a full
/// breakdown before the user commits to sending.
class _ConfirmSendSheet extends StatefulWidget {
  final String address;
  final int enteredAmount;
  final int spendable;
  final bool isMax;
  final bool isTransparent;
  final String? memo;
  final Future<void> Function(
      ({int revision, String walletId, bool testnet}) review) onConfirmed;
  final VoidCallback onCombine;

  const _ConfirmSendSheet({
    required this.address,
    required this.enteredAmount,
    required this.spendable,
    required this.isMax,
    required this.isTransparent,
    required this.memo,
    required this.onConfirmed,
    required this.onCombine,
  });

  @override
  State<_ConfirmSendSheet> createState() => _ConfirmSendSheetState();
}

class _ConfirmSendSheetState extends State<_ConfirmSendSheet> {
  bool _loading = true;
  bool _recalculating = false;
  bool _sending = false;
  String? _error;
  int _fee = 0;
  ({int revision, String walletId, bool testnet})? _review;
  bool _feeEstimated = false;
  int _sendAmount = 0;
  bool _priority = false;

  String _cleanError(String raw) {
    final s = raw.replaceFirst(RegExp(r'^(Exception|AnyhowException):\s*'), '');
    if (s.contains('InsufficientFunds') || s.contains('insufficient funds')) {
      return 'Not enough shielded funds to cover the transaction and network fee.';
    }
    if (s.toLowerCase().contains('checkpointnotfound') ||
        s.toLowerCase().contains('wallet is') &&
            s.toLowerCase().contains('blocks behind')) {
      return 'Wallet is still syncing. Please wait for sync to complete before sending.';
    }
    final first = s.split('\n').first.split('Stack backtrace').first.trim();
    if (isTooManyNotesError(first)) return first;
    if (first.length > 150) return '${first.substring(0, 150)}…';
    return first;
  }

  @override
  void initState() {
    super.initState();
    _calculateFee();
  }

  Future<void> _calculateFee() async {
    try {
      final result = await WalletService.instance.proposeSend(
        widget.address,
        widget.isMax ? 0 : widget.enteredAmount,
        memo: widget.memo,
        isMax: widget.isMax,
        priority: _priority,
      );

      if (!mounted) return;
      final wallet = WalletService.instance;
      if (!result.isExact || wallet.activeWalletId == null) {
        throw StateError('An exact transaction review is required.');
      }
      _review = (
        revision: wallet.proposalRevision,
        walletId: wallet.activeWalletId!,
        testnet: isTestnet
      );
      _sendAmount = result.sendAmount;
      _fee = result.fee;
      _feeEstimated = !result.isExact;

      if (!widget.isMax && _sendAmount + _fee > widget.spendable) {
        setState(() {
          _loading = false;
          _recalculating = false;
          _error =
              'Not enough funds. You need ${amountToString2((_sendAmount + _fee) - widget.spendable)} '
              'ZEC more to cover the network fee.';
        });
        return;
      }

      setState(() {
        _loading = false;
        _recalculating = false;
      });
    } catch (e) {
      setState(() {
        _loading = false;
        _recalculating = false;
        _error = _cleanError(e.toString());
      });
    }
  }

  void _togglePriority(bool value) {
    setState(() {
      _priority = value;
      _recalculating = true;
      _error = null;
    });
    _calculateFee();
  }

  @override
  Widget build(BuildContext context) {
    final bottomPad = MediaQuery.of(context).viewPadding.bottom;
    return Container(
      decoration: BoxDecoration(
        color: ZipherColors.surface,
        borderRadius: const BorderRadius.vertical(top: Radius.circular(24)),
        border: Border(
          top: BorderSide(color: ZipherColors.border, width: 0.5),
        ),
      ),
      padding: EdgeInsets.fromLTRB(24, 16, 24, 16 + bottomPad),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          Container(
            width: 36,
            height: 4,
            decoration: BoxDecoration(
              color: ZipherColors.text20,
              borderRadius: BorderRadius.circular(2),
            ),
          ),
          const Gap(20),
          Text(
            'Confirm Transaction',
            style: TextStyle(
              fontSize: 18,
              fontWeight: FontWeight.w600,
              color: ZipherColors.text90,
            ),
          ),
          const Gap(24),
          if (_loading) ...[
            const Gap(32),
            SizedBox(
              width: 28,
              height: 28,
              child: CircularProgressIndicator(
                color: ZipherColors.cyan,
                strokeWidth: 2,
              ),
            ),
            const Gap(12),
            Text(
              'Calculating fee...',
              style: TextStyle(fontSize: 13, color: ZipherColors.text40),
            ),
            const Gap(32),
          ] else if (_error != null) ...[
            Container(
              width: double.infinity,
              padding: const EdgeInsets.all(16),
              decoration: BoxDecoration(
                color: ZipherColors.red.withValues(alpha: 0.06),
                borderRadius: BorderRadius.circular(ZipherRadius.md),
                border: Border.all(
                  color: ZipherColors.red.withValues(alpha: 0.12),
                ),
              ),
              child: Row(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Icon(Icons.error_outline_rounded,
                      size: 18, color: ZipherColors.red),
                  const Gap(10),
                  Expanded(
                    child: Text(
                      _error!,
                      style:
                          TextStyle(fontSize: 13, color: ZipherColors.text90),
                    ),
                  ),
                ],
              ),
            ),
            const Gap(20),
            if (isTooManyNotesError(_error!)) ...[
              ZipherButton(
                label: 'Combine notes',
                icon: Icons.call_merge_rounded,
                onPressed: () {
                  Navigator.of(context).pop();
                  widget.onCombine();
                },
              ),
              const Gap(8),
            ],
            ZipherButton(
              label: 'Go back',
              kind: ZipherButtonKind.secondary,
              onPressed: () => Navigator.of(context).pop(),
            ),
          ] else ...[
            _addressRow(widget.address),
            _divider(),
            _row('Amount', '${amountToString2(_sendAmount)} ZEC'),
            _divider(),
            _row(
                'Network fee',
                _recalculating
                    ? 'Recalculating...'
                    : '${_feeEstimated ? "~" : ""}${amountToString2(_fee)} ZEC',
                valueColor: ZipherColors.text40),
            _divider(),
            Padding(
              padding: const EdgeInsets.symmetric(vertical: 6),
              child: Row(
                children: [
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          'Priority',
                          style: TextStyle(
                              fontSize: 13, color: ZipherColors.text40),
                        ),
                        const Gap(2),
                        Text(
                          'Higher fee, priority during congestion',
                          style: TextStyle(
                              fontSize: 11, color: ZipherColors.text20),
                        ),
                      ],
                    ),
                  ),
                  SizedBox(
                    height: 28,
                    child: Switch.adaptive(
                      value: _priority,
                      onChanged: _sending ? null : _togglePriority,
                      activeThumbColor: ZipherColors.cyan,
                    ),
                  ),
                ],
              ),
            ),
            _divider(),
            if (widget.memo != null && widget.memo!.isNotEmpty) ...[
              _row('Memo', widget.memo!, maxLines: 2),
              _divider(),
            ],
            _row(
              'Total',
              '${amountToString2(_sendAmount + _fee)} ZEC',
              labelStyle: TextStyle(
                fontSize: 14,
                fontWeight: FontWeight.w600,
                color: ZipherColors.text90,
              ),
              valueStyle: TextStyle(
                fontSize: 14,
                fontWeight: FontWeight.w600,
                color: ZipherColors.textPrimary,
              ),
            ),
            const Gap(28),
            ZipherButton(
              label: 'Confirm & send',
              icon: Icons.check_rounded,
              loading: _sending,
              onPressed: _recalculating
                  ? null
                  : () {
                      if (_sending || _recalculating || _review == null)
                        return;
                      setState(() => _sending = true);
                      final review = _review!;
                      Navigator.of(context).pop();
                      widget.onConfirmed(review);
                    },
            ),
            const Gap(8),
            if (!_sending)
              ZipherButton(
                label: 'Cancel',
                kind: ZipherButtonKind.secondary,
                onPressed: () => Navigator.of(context).pop(),
              ),
          ],
        ],
      ),
    );
  }

  Widget _row(
    String label,
    String value, {
    Color? valueColor,
    TextStyle? labelStyle,
    TextStyle? valueStyle,
    int maxLines = 1,
  }) {
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 10),
      child: Row(
        crossAxisAlignment:
            maxLines > 1 ? CrossAxisAlignment.start : CrossAxisAlignment.center,
        children: [
          Text(
            label,
            style: labelStyle ??
                TextStyle(fontSize: 13, color: ZipherColors.text40),
          ),
          const Gap(16),
          Expanded(
            child: Text(
              value,
              textAlign: TextAlign.end,
              maxLines: maxLines,
              overflow: TextOverflow.ellipsis,
              style: valueStyle ??
                  TextStyle(
                    fontSize: 13,
                    fontWeight: FontWeight.w500,
                    color: valueColor ?? ZipherColors.text90,
                  ),
            ),
          ),
        ],
      ),
    );
  }

  Widget _divider() => Divider(
        height: 1,
        color: ZipherColors.border.withValues(alpha: 0.3),
      );

  /// The full recipient address, never shortened, so the user can compare
  /// every character before confirming.
  Widget _addressRow(String addr) {
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 10),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text('To', style: TextStyle(fontSize: 13, color: ZipherColors.text40)),
          const Gap(6),
          SelectableText(
            addr,
            key: const Key('confirmFullAddress'),
            style: TextStyle(
              fontSize: 13,
              height: 1.4,
              fontWeight: FontWeight.w500,
              fontFamily: 'monospace',
              color: ZipherColors.text90,
            ),
          ),
        ],
      ),
    );
  }
}
