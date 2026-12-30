import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:gap/gap.dart';

import '../../services/hitl_watch_service.dart';
import '../../src/rust/api/engine_api.dart' as rust_engine;
import '../../zipher_theme.dart';
import '../utils.dart';
import 'hitl_widgets.dart';

enum _Stage { review, sending, approved, declined, withdrawn }

/// Review of a send a paired agent wants to make. Everything shown is covered
/// by the signature, so the agent cannot change it after approval.
class HitlApprovePage extends StatefulWidget {
  final rust_engine.HitlRequest request;
  const HitlApprovePage({super.key, required this.request});

  @override
  State<HitlApprovePage> createState() => _HitlApprovePageState();
}

class _HitlApprovePageState extends State<HitlApprovePage> {
  _Stage _stage = _Stage.review;
  Timer? _tick;

  rust_engine.HitlRequest get _req => widget.request;
  /// The request names its own network; a testnet agent moves TAZ.
  String get _unit => _req.network == 'test' ? 'TAZ' : 'ZEC';

  static int _now() => DateTime.now().millisecondsSinceEpoch ~/ 1000;

  /// When the countdown ends on this phone's clock. The agent's clock decides;
  /// if the two disagree, count from now instead of calling it expired.
  late final int _deadline = () {
    final now = _now(), created = _req.createdAt.toInt(), expires = _req.expiresAt.toInt();
    return now > expires || now < created - 60 ? now + _window : expires;
  }();

  int get _remaining => (_deadline - _now()).clamp(0, 600);

  /// A moment to read before Approve works: a tap meant for the screen
  /// underneath must not approve a payment.
  bool _armed = false;
  Timer? _arm;

  int get _window => (_req.expiresAt - _req.createdAt).toInt().clamp(1, 600);

  @override
  void initState() {
    super.initState();
    HapticFeedback.mediumImpact();
    _arm = Timer(const Duration(milliseconds: 1500), () {
      if (mounted) setState(() => _armed = true);
    });
    HitlWatchService.instance.withdrawn.addListener(_onWithdrawn);
    _tick = Timer.periodic(const Duration(seconds: 1), (_) {
      if (mounted && _stage == _Stage.review) setState(() {});
    });
  }

  @override
  void dispose() {
    HitlWatchService.instance.approvalClosed(_req.approvalId);
    HitlWatchService.instance.withdrawn.removeListener(_onWithdrawn);
    _tick?.cancel();
    _arm?.cancel();
    super.dispose();
  }

  /// An approval was sent but no confirmation came back. From then on this
  /// phone cannot know whether the payment went through.
  bool _maybeApproved = false;

  void _onWithdrawn() {
    if (!mounted || _stage != _Stage.review || HitlWatchService.instance.withdrawn.value != _req.approvalId) return;
    setState(() => _stage = _Stage.withdrawn);
    _closeSoon();
  }

  Future<void> _closeSoon() async {
    await Future.delayed(const Duration(milliseconds: 1800));
    if (mounted) hitlCloseSelf(context);
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      backgroundColor: ZipherColors.bg,
      appBar: AppBar(
        backgroundColor: ZipherColors.bg,
        automaticallyImplyLeading: false,
        leading: _stage == _Stage.review ? hitlCloseButton(context) : null,
        title: const Text('Approve payment',
            style: TextStyle(color: ZipherColors.text90, fontSize: 17, fontWeight: FontWeight.w600)),
      ),
      body: SafeArea(
        child: AnimatedSwitcher(
          duration: const Duration(milliseconds: 250),
          child: switch (_stage) {
            _Stage.approved => const HitlDone(
                key: ValueKey('ok'),
                icon: Icons.check_rounded,
                color: ZipherColors.green,
                title: 'Approved',
                subtitle: 'Your agent will send it now.',
              ),
            _Stage.declined => const HitlDone(
                key: ValueKey('no'),
                icon: Icons.close_rounded,
                color: ZipherColors.text60,
                title: 'Declined',
                subtitle: 'Nothing was sent.',
              ),
            _Stage.withdrawn => HitlDone(
                key: const ValueKey('gone'),
                icon: Icons.undo_rounded,
                color: ZipherColors.text60,
                title: _maybeApproved ? 'Check with your agent' : 'No longer needed',
                subtitle: _maybeApproved
                    ? 'Your approval may have arrived, so this payment may have been sent.'
                    : 'Your agent withdrew this request, or it expired. Nothing was sent.',
              ),
            _ => _review(),
          },
        ),
      ),
    );
  }

  Widget _review() {
    final expired = _remaining == 0;
    final agent = HitlWatchService.instance.agentName ?? 'Your agent';
    final busy = _stage == _Stage.sending;
    final mins = _remaining ~/ 60;
    final secs = (_remaining % 60).toString().padLeft(2, '0');

    final details = ListView(
      padding: const EdgeInsets.symmetric(horizontal: ZipherColors.pagePadding),
      children: [
        const Gap(ZipherSpacing.sm),
        const Center(child: HitlBadge(icon: Icons.smart_toy_rounded)),
        const Gap(ZipherSpacing.md),
        Text(agent,
            textAlign: TextAlign.center,
            style: const TextStyle(color: ZipherColors.text90, fontSize: 18, fontWeight: FontWeight.w600)),
        const Gap(4),
        const Text('is asking to send',
            textAlign: TextAlign.center, style: TextStyle(color: ZipherColors.text60, fontSize: 15)),
        if (_req.network == 'test') ...[
          const Gap(6),
          const Center(
              child: Text('TESTNET',
                  style: TextStyle(
                      color: ZipherColors.orange,
                      fontSize: 11,
                      fontWeight: FontWeight.w700,
                      letterSpacing: 0.8))),
        ],
        const Gap(ZipherSpacing.lg),
        // The amount stands on the page itself; only details sit in a card.
        Column(children: [
          Text('${formatZat(_req.amount)} $_unit',
              style: ZipherType.hero.copyWith(fontSize: 40)),
          const Gap(6),
          Text('+ ${formatZat(_req.fee)} $_unit network fee',
              style: ZipherType.subhead.copyWith(fontFeatures: const [FontFeature.tabularFigures()])),
          const Gap(2),
          Text('Total ${formatZat(_req.amount + _req.fee)} $_unit',
              style: ZipherType.subhead.copyWith(fontFeatures: const [FontFeature.tabularFigures()])),
        ]),
        const Gap(ZipherSpacing.lg),
        if (_req.publicAddress) ...[
          const HitlNotice(
              text: 'This is a public address. Anyone can see this amount and who received it.'),
          const Gap(ZipherSpacing.md),
        ],
        HitlCard(
          child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
            // The wallet open on this phone is not the one that pays.
            const HitlDetail(label: 'From', value: 'Your agent’s wallet, on your computer'),
            const Gap(ZipherSpacing.md),
            HitlDetail(
              label: 'To',
              value: groupAddress(_req.address),
              mono: true,
              trailing: GestureDetector(
                onTap: () {
                  Clipboard.setData(ClipboardData(text: _req.address));
                  HapticFeedback.selectionClick();
                  ScaffoldMessenger.of(context)
                      .showSnackBar(const SnackBar(content: Text('Address copied')));
                },
                child: const Icon(Icons.copy_rounded, size: 16, color: ZipherColors.text40),
              ),
            ),
            if (_req.memo != null && _req.memo!.isNotEmpty) ...[
              const Gap(ZipherSpacing.md),
              HitlDetail(
                  label: _req.invoiceId != null ? 'Payment reference' : 'Message, written by your agent',
                  value: _req.memo!),
            ],
            if (_req.contextId != null && _req.contextId!.isNotEmpty) ...[
              const Gap(ZipherSpacing.md),
              HitlDetail(label: 'Reference, written by your agent', value: _req.contextId!),
            ],
          ]),
        ),
        if (_req.invoiceId != null) ...[
          const Gap(ZipherSpacing.md),
          HitlCard(
            child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
              HitlDetail(label: 'Shop', value: _req.shop ?? 'The shop gave no name'),
              if (_req.item != null) ...[
                const Gap(ZipherSpacing.md),
                HitlDetail(label: 'For', value: _req.item!),
              ],
              const Gap(ZipherSpacing.sm),
              const Text('The shop wrote this. Check that you know it.',
                  style: TextStyle(color: ZipherColors.text40, fontSize: 12)),
            ]),
          ),
        ],
        const Gap(ZipherSpacing.lg),
      ],
    );

    // Actions stay pinned above the home indicator, like a system sheet.
    final actions = Padding(
      padding: const EdgeInsets.fromLTRB(
          ZipherColors.pagePadding, ZipherSpacing.smMd, ZipherColors.pagePadding, ZipherSpacing.sm),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (!expired) ...[
            // Pinned with the buttons, so long details can't hide it.
            Row(children: [
              Expanded(
                child: ClipRRect(
                  borderRadius: BorderRadius.circular(ZipherRadius.full),
                  child: LinearProgressIndicator(
                    value: _remaining / _window,
                    minHeight: 3,
                    backgroundColor: ZipherColors.border,
                    color: _remaining < 60 ? ZipherColors.warm : ZipherColors.cyan,
                  ),
                ),
              ),
              const Gap(ZipherSpacing.smMd),
              Text('$mins:$secs',
                  style: const TextStyle(
                      color: ZipherColors.text40,
                      fontSize: 13,
                      fontFamily: 'JetBrainsMono',
                      fontFamilyFallback: hitlMonoFallback)),
            ]),
            const Gap(ZipherSpacing.smMd),
          ],
          if (expired) ...[
            const Text('This request expired. Ask your agent to try again if you still want to send it.',
                textAlign: TextAlign.center, style: TextStyle(color: ZipherColors.text60, fontSize: 14, height: 1.4)),
            const Gap(ZipherSpacing.md),
            ZipherWidgets.ghostButton(label: 'Close', onPressed: () => hitlCloseSelf(context)),
          ] else if (busy)
            const Padding(
              padding: EdgeInsets.all(ZipherSpacing.md),
              child: Center(child: CircularProgressIndicator(strokeWidth: 2, color: Colors.white)),
            )
          else ...[
            IgnorePointer(
              ignoring: !_armed,
              child: AnimatedOpacity(
                opacity: _armed ? 1 : 0.4,
                duration: const Duration(milliseconds: 200),
                child: ZipherWidgets.gradientButton(label: 'Approve', onPressed: () => _decide(true)),
              ),
            ),
            const Gap(ZipherSpacing.smMd),
            ZipherWidgets.ghostButton(label: 'Decline', onPressed: () => _decide(false)),
            const Gap(ZipherSpacing.sm),
            const Text('Payments can’t be reversed once sent.',
                textAlign: TextAlign.center, style: TextStyle(color: ZipherColors.text40, fontSize: 12)),
          ],
        ],
      ),
    );

    return Column(
      key: const ValueKey('review'),
      children: [Expanded(child: details), actions],
    );
  }

  Future<void> _decide(bool approved) async {
    HapticFeedback.selectionClick();
    if (approved) {
      final ok = await requireSigningAuthorization(
        context,
        actionSummary: 'Approve sending ${formatZat(_req.amount)} $_unit to ${shortAddress(_req.address)}',
      );
      // It may have been withdrawn while the owner was authenticating.
      if (!ok || !mounted || _stage != _Stage.review) return;
    }
    setState(() => _stage = _Stage.sending);
    try {
      await HitlWatchService.instance.submitDecision(_req, approved: approved);
    } catch (e) {
      if (!mounted) return;
      if (approved) _maybeApproved = true;
      HapticFeedback.heavyImpact();
      setState(() => _stage = _Stage.review);
      ScaffoldMessenger.of(context).showSnackBar(SnackBar(
          content: Text(approved
              ? hitlMessage(e, fallback: 'Your approval may not have arrived. Check your connection and try again.')
              : hitlMessage(e))));
      return;
    }
    if (!mounted) return;
    approved ? HapticFeedback.mediumImpact() : HapticFeedback.lightImpact();
    setState(() => _stage = approved ? _Stage.approved : _Stage.declined);
    await Future.delayed(const Duration(milliseconds: 1400));
    if (mounted) hitlCloseSelf(context);
  }
}
