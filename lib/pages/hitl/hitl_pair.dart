import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:gap/gap.dart';

import '../../services/hitl_watch_service.dart';
import '../../src/rust/api/engine_api.dart' as rust_engine;
import '../../zipher_theme.dart';
import '../utils.dart';
import 'hitl_widgets.dart';

/// Confirms a pairing code before this phone starts approving an agent's
/// payments. The code must match what `zipher pair` shows, so a link
/// from anywhere else can't pair silently.
class HitlPairPage extends StatefulWidget {
  final HitlPairingArgs args;
  /// Tests start on the confirm-on-computer step.
  @visibleForTesting
  final String? debugPairedCode;
  const HitlPairPage({super.key, required this.args, this.debugPairedCode});

  @override
  State<HitlPairPage> createState() => _HitlPairPageState();
}

class _HitlPairPageState extends State<HitlPairPage> {
  bool _busy = false;
  bool _done = false;
  bool _askPush = false;
  /// Set once the phone answered: the operator confirms it in the terminal.
  late String? _pairedCode = widget.debugPairedCode;
  /// Not in use, and not stored, until the computer confirms.
  rust_engine.HitlStagedPairing? _staged;
  Timer? _wait;

  @override
  void dispose() {
    _wait?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      backgroundColor: ZipherColors.bg,
      appBar: AppBar(
        backgroundColor: ZipherColors.bg,
        automaticallyImplyLeading: false,
        leading: _done || _pairedCode != null ? null : hitlCloseButton(context),
        title: const Text('Pair agent',
            style: TextStyle(color: ZipherColors.text90, fontSize: 17, fontWeight: FontWeight.w600)),
      ),
      body: SafeArea(
        child: AnimatedSwitcher(
          duration: const Duration(milliseconds: 250),
          child: _pairedCode != null && !_askPush && !_done
              ? _confirmOnComputer(_pairedCode!)
              : _askPush
              ? HitlPushChoice(
                  key: const ValueKey('push'),
                  agentName: widget.args.preview.agentName,
                  onDone: _finish,
                )
              : _done
              ? HitlDone(
                  key: const ValueKey('done'),
                  icon: Icons.check_rounded,
                  color: ZipherColors.green,
                  title: 'Paired',
                  subtitle: 'Payments from ${widget.args.preview.agentName} will ask you here first.',
                )
              : _confirm(),
        ),
      ),
    );
  }

  Widget _confirm() {
    final p = widget.args.preview;
    final code = p.checkCode;
    final replacing = HitlWatchService.instance.isPaired;

    final details = ListView(
      padding: const EdgeInsets.symmetric(horizontal: ZipherColors.pagePadding),
      children: [
        const Gap(ZipherSpacing.lg),
        const Center(child: HitlBadge(icon: Icons.link_rounded)),
        const Gap(ZipherSpacing.md),
        Text(p.agentName,
            textAlign: TextAlign.center,
            style: const TextStyle(color: ZipherColors.text90, fontSize: 20, fontWeight: FontWeight.w700)),
        const Gap(6),
        const Text('wants to ask you before it makes payments.',
            textAlign: TextAlign.center, style: TextStyle(color: ZipherColors.text60, fontSize: 15, height: 1.4)),
        const Gap(ZipherSpacing.xl),
        HitlCard(
          padding: const EdgeInsets.symmetric(vertical: ZipherSpacing.lg, horizontal: ZipherSpacing.md),
          child: Column(children: [
            const Text('Pairing code',
                style: TextStyle(color: ZipherColors.text40, fontSize: 13, fontWeight: FontWeight.w500)),
            const Gap(ZipherSpacing.sm),
            Text('${code.substring(0, 3)} ${code.substring(3)}',
                style: const TextStyle(
                    color: ZipherColors.text90,
                    fontSize: 36,
                    fontWeight: FontWeight.w700,
                    fontFamily: 'JetBrainsMono',
                    fontFamilyFallback: hitlMonoFallback,
                    letterSpacing: 2)),
            const Gap(ZipherSpacing.sm),
            const Text('Make sure this matches the code on your computer.',
                textAlign: TextAlign.center, style: TextStyle(color: ZipherColors.text60, fontSize: 14)),
          ]),
        ),
        const Gap(ZipherSpacing.lg),
        if (!p.defaultRelay) ...[
          HitlNotice(text: 'This agent uses its own relay: ${p.relayHost}. Go on only if you set it up.'),
          const Gap(ZipherSpacing.md),
        ],
        _point(Icons.lock_rounded, 'End-to-end encrypted. Only this phone can read requests.'),
        _point(Icons.verified_user_rounded, 'You approve each payment here, unless you change that on your computer.'),
        if (p.defaultRelay) _point(Icons.route_rounded, 'Requests travel through ${p.relayHost}, which can’t read them.'),
        if (replacing)
          _point(Icons.swap_horiz_rounded,
              'Replaces ${HitlWatchService.instance.agentName ?? 'your current agent'}. It will no longer be able to ask you.'),
        const Gap(ZipherSpacing.lg),
      ],
    );

    final actions = Padding(
      padding: const EdgeInsets.fromLTRB(
          ZipherColors.pagePadding, ZipherSpacing.smMd, ZipherColors.pagePadding, ZipherSpacing.sm),
      child: _busy
          ? const Padding(
              padding: EdgeInsets.all(ZipherSpacing.md),
              child: Center(child: CircularProgressIndicator(strokeWidth: 2, color: Colors.white)),
            )
          : Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                ZipherWidgets.gradientButton(label: 'Pair', onPressed: _pair),
                const Gap(ZipherSpacing.smMd),
                ZipherWidgets.ghostButton(label: 'Cancel', onPressed: () => hitlCloseSelf(context)),
              ],
            ),
    );

    return Column(
      key: const ValueKey('confirm'),
      children: [Expanded(child: details), actions],
    );
  }

  Widget _point(IconData icon, String text) => Padding(
        padding: const EdgeInsets.only(bottom: ZipherSpacing.smMd),
        child: Row(crossAxisAlignment: CrossAxisAlignment.start, children: [
          Icon(icon, size: 18, color: ZipherColors.cyan.withValues(alpha: 0.8)),
          const Gap(ZipherSpacing.smMd),
          Expanded(
            child: Text(text, style: const TextStyle(color: ZipherColors.text60, fontSize: 14, height: 1.4)),
          ),
        ]),
      );

  Future<void> _pair() async {
    HapticFeedback.selectionClick();
    final ok = await requireSigningAuthorization(
      context,
      actionSummary: 'Pair ${widget.args.preview.agentName}',
    );
    if (!ok || !mounted) return;
    setState(() => _busy = true);
    final rust_engine.HitlStagedPairing staged;
    try {
      staged = await HitlWatchService.instance.beginPairing(widget.args.uri);
    } catch (e) {
      _failed(e);
      return;
    }
    if (!mounted) return;
    HapticFeedback.mediumImpact();
    setState(() {
      _busy = false;
      _staged = staged;
      _pairedCode = staged.code;
    });
    _checkSoon();
  }

  void _checkSoon() => _wait = Timer(const Duration(seconds: 2), _check);

  /// Wait for the owner to confirm on the computer.
  Future<void> _check() async {
    final staged = _staged;
    if (staged == null || !mounted) return;
    try {
      if (!await HitlWatchService.instance.finishPairing(staged)) {
        _checkSoon();
        return;
      }
    } catch (e) {
      final message = hitlMessage(e, fallback: '');
      // A dropped connection: the computer's answer is still there.
      if (message.isEmpty) {
        _checkSoon();
      } else {
        _failed(e);
      }
      return;
    }
    _staged = null;
    if (mounted) await _afterConfirm();
  }

  void _failed(Object e) {
    if (!mounted) return;
    HapticFeedback.heavyImpact();
    setState(() {
      _busy = false;
      _staged = null;
      _pairedCode = null;
    });
    ScaffoldMessenger.of(context).showSnackBar(SnackBar(
        content: Text(hitlMessage(e, fallback: 'Couldn’t pair. Check your connection and try again.'))));
  }

  /// The last step happens on the computer: the operator types "y" only if
  /// it shows this same code. If someone else scanned the pairing code first,
  /// the codes differ and the agent refuses that phone.
  Widget _confirmOnComputer(String code) {
    return Column(
      key: const ValueKey('confirm-computer'),
      children: [
        Expanded(
          child: ListView(
            padding: const EdgeInsets.symmetric(horizontal: ZipherColors.pagePadding),
            children: [
              const Gap(ZipherSpacing.lg),
              const Center(child: HitlBadge(icon: Icons.laptop_mac_rounded)),
              const Gap(ZipherSpacing.md),
              const Text('Confirm on your computer',
                  textAlign: TextAlign.center,
                  style: TextStyle(color: ZipherColors.text90, fontSize: 20, fontWeight: FontWeight.w700)),
              const Gap(6),
              const Text('Your terminal is asking whether this phone shows the same code.',
                  textAlign: TextAlign.center,
                  style: TextStyle(color: ZipherColors.text60, fontSize: 15, height: 1.4)),
              const Gap(ZipherSpacing.xl),
              HitlCard(
                padding: const EdgeInsets.symmetric(vertical: ZipherSpacing.lg, horizontal: ZipherSpacing.md),
                child: Column(children: [
                  Text('${code.substring(0, 3)} ${code.substring(3)}',
                      style: const TextStyle(
                          color: ZipherColors.text90,
                          fontSize: 36,
                          fontWeight: FontWeight.w700,
                          fontFamily: 'JetBrainsMono',
                          fontFamilyFallback: hitlMonoFallback,
                          letterSpacing: 2)),
                  const Gap(ZipherSpacing.sm),
                  const Text('Type y only if your computer shows this code. If it shows another one, someone else is trying to pair.',
                      textAlign: TextAlign.center, style: TextStyle(color: ZipherColors.text60, fontSize: 14)),
                ]),
              ),
            ],
          ),
        ),
        Padding(
          padding: const EdgeInsets.fromLTRB(
              ZipherColors.pagePadding, ZipherSpacing.smMd, ZipherColors.pagePadding, ZipherSpacing.sm),
          child: Column(mainAxisSize: MainAxisSize.min, crossAxisAlignment: CrossAxisAlignment.stretch, children: [
            const Row(mainAxisAlignment: MainAxisAlignment.center, children: [
              SizedBox(
                  width: 16, height: 16, child: CircularProgressIndicator(strokeWidth: 2, color: ZipherColors.text60)),
              Gap(ZipherSpacing.smMd),
              Flexible(
                  child: Text('Waiting for your computer…',
                      style: TextStyle(color: ZipherColors.text60, fontSize: 15))),
            ]),
            const Gap(ZipherSpacing.md),
            ZipherWidgets.ghostButton(label: 'Cancel', onPressed: () => hitlCloseSelf(context)),
          ]),
        ),
      ],
    );
  }

  Future<void> _afterConfirm() async {
    HapticFeedback.selectionClick();
    if (HitlWatchService.instance.pushSupported && !HitlWatchService.instance.pushEnabled) {
      setState(() => _askPush = true);
    } else {
      await _finish();
    }
  }

  Future<void> _finish() async {
    if (!mounted) return;
    setState(() {
      _askPush = false;
      _done = true;
    });
    await Future.delayed(const Duration(milliseconds: 1600));
    if (mounted) hitlCloseSelf(context);
  }
}
