import 'dart:async';
import 'dart:math';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:go_router/go_router.dart';
import 'package:path_provider/path_provider.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../coin/coins.dart';
import '../router.dart';
import '../src/rust/api/engine_api.dart' as rust_engine;
import 'app_log.dart';

final _log = createLogger();

/// Approvals for remote agents (zipher-cli / zipher-mcp-server), protocol v2.
///
/// The relay only carries fixed-size ciphertext in a mailbox that changes every
/// day, reached over Tor by default. The pairing, with this phone's signing
/// key, lives in platform secure storage. Encryption keys change every day and
/// old ones are erased. Logs never include addresses or amounts.
///
/// Push is opt-in: with it on, the agent hands this device's push token to the
/// relay with each request (the relay does not keep it), and Apple sees when a
/// wake-up arrives, never what it is for.
class HitlWatchService {
  HitlWatchService._();
  static final instance = HitlWatchService._();

  static const _storage = FlutterSecureStorage(
    aOptions: AndroidOptions(encryptedSharedPreferences: true),
    iOptions: IOSOptions(
      accessibility: KeychainAccessibility.first_unlock_this_device,
    ),
  );
  static const _pairingKey = 'hitl_pairing_v2';
  static const _v1Keys = ['hitl_phone_keys_v1', 'hitl_pairing_v1'];
  static const _pairAgainPref = 'hitl_pair_again';
  static const _answeredPref = 'hitl_answered';
  static const _torPref = 'hitl_tor';
  static const _pushPref = 'hitl_push';
  static const _pushRefreshedPref = 'hitl_push_refreshed_day';
  static const _pairedAtPref = 'hitl_paired_at';
  static const _push = MethodChannel('zipher/push');

  Timer? _timer;
  bool _polling = false;
  final _shownIds = <String>{};

  /// Requests answered on this phone, oldest first. Never shown again, even if
  /// the relay repeats them.
  final _answered = <String>[];

  /// The one request on screen. Others wait, so an approval cannot land on a
  /// request that slid in under the finger.
  String? _openId;
  String? _pairingJson;
  String? _agentName;
  String? _relayHost;
  bool _defaultRelay = true;
  DateTime? _keysCheckedAt;
  bool _useTor = true;
  /// Whether notifications are on. Screens listen to it: it can change while they are open.
  final push = ValueNotifier<bool>(false);
  String? _stateDir;

  /// Drives the home indicator and the Agent screen.
  final paired = ValueNotifier<bool>(false);

  /// Something the owner should know about the connection, or null.
  final problem = ValueNotifier<String?>(null);

  /// Requests the agent took back, or that ran out, while on screen.
  final withdrawn = ValueNotifier<String?>(null);

  /// A request for the network the app is not on, in words, or null. Such a
  /// request is never shown for approval; the owner is told to switch.
  final otherNetwork = ValueNotifier<String?>(null);
  final _announcedIds = <String>{};

  /// An older pairing stopped working and has to be made again.
  bool _pairAgain = false;
  bool get pairAgain => _pairAgain && !isPaired;

  bool get isPaired => _pairingJson != null;
  int? _pairedAt;
  int? get pairedAt => _pairedAt;
  String? get agentName => _agentName;
  String? get relayHost => _relayHost;
  bool get usesDefaultRelay => _defaultRelay;
  bool get useTor => _useTor;
  bool get pushEnabled => push.value;
  /// Push wake-ups need APNs; Android keeps checking while the app is open.
  bool get pushSupported => defaultTargetPlatform == TargetPlatform.iOS;

  Future<String> _dir() async =>
      _stateDir ??= (await getApplicationDocumentsDirectory()).path;

  @visibleForTesting
  void debugSetPaired(String? agentName, {String relayHost = 'relay.atmospherelabs.dev', bool defaultRelay = true}) {
    _relayHost = relayHost;
    _defaultRelay = defaultRelay;
    _agentName = agentName;
    _pairingJson = agentName == null ? null : '{}';
    paired.value = agentName != null;
  }

  Future<void> init() async {
    final prefs = await SharedPreferences.getInstance();
    _useTor = prefs.getBool(_torPref) ?? true;
    push.value = prefs.getBool(_pushPref) ?? false;
    _pairAgain = prefs.getBool(_pairAgainPref) ?? false;
    _answered.addAll(prefs.getStringList(_answeredPref) ?? const []);
    try {
      // Version 1 pairings cannot be upgraded: both sides need new keys.
      for (final key in _v1Keys) {
        if (await _storage.read(key: key) == null) continue;
        await _storage.delete(key: key);
        _pairAgain = true;
        await prefs.setBool(_pairAgainPref, true);
      }
      _pairingJson = await _storage.read(key: _pairingKey);
      if (_pairingJson != null) {
        try {
          await _openPairing();
        } catch (e) {
          _log.w('[HITL] Stored pairing cannot be used');
          problem.value = hitlMessage(e, fallback: 'This pairing cannot be read. Unpair, then pair again.');
        }
      }
      _pairedAt = prefs.getInt(_pairedAtPref);
      paired.value = _pairingJson != null;
    } on PlatformException catch (e) {
      _log.w('[HITL] Secure storage unavailable: ${e.code}');
    }
  }

  /// Read the pairing and erase keys that are no longer needed.
  Future<void> _openPairing() async {
    final json = _pairingJson!;
    final info = await rust_engine.hitlOpenPairing(pairingJson: json);
    if (!identical(json, _pairingJson)) return;
    _agentName = info.agentName;
    _relayHost = info.relayHost;
    _defaultRelay = info.defaultRelay;
    _keysCheckedAt = DateTime.now();
    final updated = info.updatedJson;
    if (updated != null) {
      await _storage.write(key: _pairingKey, value: updated);
      _pairingJson = updated;
    }
  }

  /// A `zipher://pair` link was opened or scanned. Never pairs silently:
  /// shows the confirmation screen with the check code.
  /// Returns false when the link is not usable.
  Future<bool> openPairing(String uri) async {
    final rust_engine.HitlPairingPreview preview;
    try {
      preview = await rust_engine.hitlPreviewPairing(uri: uri);
    } catch (e) {
      _log.w('[HITL] Ignored an invalid pairing link: $e');
      return false;
    }
    // A link that launches the app can arrive while it is still unlocking or
    // loading the wallet. Wait for the navigator instead of dropping it.
    var context = rootNavigatorKey.currentContext;
    for (var i = 0; i < 60 && (context == null || !context.mounted); i++) {
      await Future.delayed(const Duration(milliseconds: 500));
      context = rootNavigatorKey.currentContext;
    }
    if (context == null || !context.mounted) {
      _log.w('[HITL] Pairing link arrived but the app never became ready');
      return false;
    }
    try {
      GoRouter.of(context).push('/hitl/pair', extra: HitlPairingArgs(uri, preview));
      _log.i('[HITL] Showing pairing confirmation');
      return true;
    } catch (e) {
      _log.e('[HITL] Could not open pairing confirmation: $e');
      return false;
    }
  }

  /// Called after the user confirmed the check code and authenticated.
  /// Returns the code to compare with the computer. Nothing is stored and the
  /// current pairing stays in use until [finishPairing] succeeds.
  Future<rust_engine.HitlStagedPairing> beginPairing(String uri) async =>
      rust_engine.hitlBeginPairing(uri: uri, stateDir: await _dir(), useTor: _useTor);

  /// Look once whether the owner confirmed on the computer. True once paired.
  Future<bool> finishPairing(rust_engine.HitlStagedPairing staged) async {
    final pairing = await rust_engine.hitlFinishPairing(
        stagedJson: staged.stagedJson, stateDir: await _dir(), useTor: _useTor);
    if (pairing == null) return false;
    final old = _pairingJson;
    await _storage.write(key: _pairingKey, value: pairing);
    _pairingJson = pairing;
    await _openPairing();
    _pairedAt = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    final prefs = await SharedPreferences.getInstance();
    await prefs.setInt(_pairedAtPref, _pairedAt!);
    await prefs.remove(_pairAgainPref);
    await prefs.remove(_pushRefreshedPref);
    _pairAgain = false;
    problem.value = null;
    paired.value = true;
    _shownIds.clear();
    if (old != null) {
      unawaited(rust_engine
          .hitlUnpair(pairingJson: old, stateDir: await _dir(), useTor: _useTor)
          .catchError((_) {}));
    }
    _log.i('[HITL] Paired with an agent');
    start();
    // The computer waits a moment to learn how to wake this phone.
    if (!pushSupported || push.value) unawaited(_tellAgentHowToWake());
    return true;
  }

  Future<void> unpair() async {
    stop();
    final old = _pairingJson;
    _pairingJson = null;
    _agentName = null;
    _pairedAt = null;
    problem.value = null;
    otherNetwork.value = null;
    await _storage.delete(key: _pairingKey);
    paired.value = false;
    (await SharedPreferences.getInstance()).remove(_pairedAtPref);
    if (push.value) {
      await _setPushPref(false);
      unawaited(_push.invokeMethod('unregister').catchError((_) {}));
    }
    if (old != null) {
      try {
        await rust_engine.hitlUnpair(pairingJson: old, stateDir: await _dir(), useTor: _useTor);
      } catch (_) {
        // The mailboxes also expire on the relay side.
      }
    }
    _log.i('[HITL] Unpaired');
  }

  void start() {
    if (_pairingJson == null || _timer != null) return;
    _scheduleNext();
    poll();
  }

  /// Uneven gaps, so the rhythm of checks does not mark this phone.
  void _scheduleNext() {
    _timer = Timer(Duration(milliseconds: 4000 + _random.nextInt(3000)), () {
      _scheduleNext();
      poll();
    });
  }

  static final _random = Random.secure();

  void stop() {
    _timer?.cancel();
    _timer = null;
  }

  void onAppResumed() {
    // Requests closed without a decision come back when the app returns.
    _shownIds.removeWhere((id) => id != _openId);
    if (_pairingJson != null) {
      poll();
      unawaited(_refreshWakeIfDue());
    }
  }

  // ---------------------------------------------------------------------------
  // Settings
  // ---------------------------------------------------------------------------

  Future<void> setUseTor(bool on) async {
    _useTor = on;
    final prefs = await SharedPreferences.getInstance();
    await prefs.setBool(_torPref, on);
    _log.i('[HITL] Relay route: ${on ? 'Tor' : 'direct'}');
  }

  Future<void> _setPushPref(bool on) async {
    push.value = on;
    final prefs = await SharedPreferences.getInstance();
    await prefs.setBool(_pushPref, on);
    if (!on) await prefs.remove(_pushRefreshedPref);
  }

  /// Ask iOS for permission, then tell the agent how to wake this phone.
  Future<PushResult> enablePush() async {
    if (_pairingJson == null || !pushSupported) return PushResult.failed;
    final String? token;
    try {
      token = await _push.invokeMethod<String>('register');
    } on PlatformException catch (e) {
      return e.code == 'denied' ? PushResult.denied : PushResult.failed;
    }
    if (token == null) return PushResult.failed;
    await _sendWake(token);
    await _setPushPref(true);
    await _markWakeSent();
    _log.i('[HITL] Notifications on');
    return PushResult.on;
  }

  Future<void> _sendWake(String? token) async {
    final pairing = _pairingJson;
    if (pairing == null) return;
    final sandbox = token != null && (await _push.invokeMethod<bool>('isSandbox') ?? false);
    await rust_engine.hitlSetWake(
        pairingJson: pairing, apnsToken: token, sandbox: sandbox, stateDir: await _dir(), useTor: _useTor);
  }

  /// The owner chose no notifications while pairing.
  Future<void> declinePush() => _tellAgentHowToWake();

  Future<void> _tellAgentHowToWake() async {
    try {
      if (push.value) {
        await enablePush();
      } else {
        await _sendWake(null);
        await _markWakeSent();
      }
    } catch (_) {
      _log.w('[HITL] Could not send the notification setting');
    }
  }

  /// iOS only asks once; after a refusal the switch lives in Settings.
  Future<void> openNotificationSettings() => _push.invokeMethod('openSettings');

  Future<void> disablePush() async {
    await _setPushPref(false);
    unawaited(_push.invokeMethod('unregister').catchError((_) {}));
    await _tellAgentHowToWake();
    _log.i('[HITL] Notifications off');
  }

  int get _today => DateTime.now().toUtc().millisecondsSinceEpoch ~/ 86400000;

  Future<void> _markWakeSent() async {
    final prefs = await SharedPreferences.getInstance();
    await prefs.setInt(_pushRefreshedPref, _today);
  }

  /// Apple can replace the token, and the agent may have missed the last note:
  /// repeat it once a day, in the mailbox this phone checks anyway.
  Future<void> _refreshWakeIfDue() async {
    if (!pushSupported || _pairingJson == null) return;
    final prefs = await SharedPreferences.getInstance();
    if (prefs.getInt(_pushRefreshedPref) == _today) return;
    await _tellAgentHowToWake();
  }

  Future<void> poll() async {
    if (_polling || _pairingJson == null) return;
    _polling = true;
    String? pairing;
    try {
      // Startup replaces the whole screen stack when it lands on the wallet;
      // wait for that, or an approval shown now would be wiped.
      if (!_appReady()) return;
      final checked = _keysCheckedAt;
      if (checked == null || DateTime.now().difference(checked).abs() > const Duration(minutes: 10)) {
        await _openPairing();
      }
      pairing = _pairingJson;
      if (pairing == null) return;
      final requests = await rust_engine.hitlFetchRequests(
          pairingJson: pairing, stateDir: await _dir(), useTor: _useTor);
      if (!identical(pairing, _pairingJson)) return;
      problem.value = null;
      final open = _openId;
      if (open != null) {
        if (!requests.any((r) => r.approvalId == open)) withdrawn.value = open;
        return;
      }
      _noteOtherNetwork(requests);
      for (final r in requests) {
        if (_answered.contains(r.approvalId) ||
            !claimHitlRequestForDisplay(
                approvalId: r.approvalId,
                requestNetwork: r.network,
                testnet: isTestnet,
                shownIds: _shownIds)) continue;
        _log.i('[HITL] Approval request received');
        _showApproval(r);
        break;
      }
    } catch (e) {
      // About a pairing that was replaced while we waited for the relay.
      if (pairing != null && !identical(pairing, _pairingJson)) return;
      final text = e.toString();
      if (text.contains('This agent was unpaired')) {
        // Proven by the agent, so there is nothing left to ask for.
        _log.i('[HITL] Agent unpaired; clearing local pairing');
        await unpair();
      } else {
        if (text.contains('without proof') || text.contains('clock') || text.contains('Pair your agent again')) {
          problem.value = hitlMessage(e);
        }
        _log.w('[HITL] Poll failed');
      }
    } finally {
      _polling = false;
    }
  }

  /// Sign and send the decision. The caller must have shown the full request
  /// and passed the auth barrier before approving.
  Future<void> submitDecision(rust_engine.HitlRequest request,
      {required bool approved}) async {
    final pairing = _pairingJson;
    if (pairing == null) throw StateError('No agent is paired');
    await rust_engine.hitlSubmitDecision(
      pairingJson: pairing,
      requestJson: request.requestJson,
      approved: approved,
      stateDir: await _dir(),
      useTor: _useTor,
    );
    _answered.add(request.approvalId);
    if (_answered.length > 50) _answered.removeAt(0);
    await (await SharedPreferences.getInstance()).setStringList(_answeredPref, _answered);
    _log.i('[HITL] Decision sent');
  }

  /// Without this, a held request looks like an agent that never asked.
  void _noteOtherNetwork(List<rust_engine.HitlRequest> requests) {
    final held = requests
        .where((r) => !_answered.contains(r.approvalId) && r.network != (isTestnet ? 'test' : 'main'))
        .toList();
    otherNetwork.value =
        held.isEmpty ? null : hitlOtherNetworkMessage(_agentName ?? 'Your agent', testnet: isTestnet);
    if (held.isEmpty) return;
    var isNew = false;
    for (final r in held) {
      if (_announcedIds.add(r.approvalId)) isNew = true;
    }
    final context = rootNavigatorKey.currentContext;
    if (!isNew || context == null || !context.mounted) return;
    _log.i('[HITL] Request for the other network held');
    ScaffoldMessenger.maybeOf(context)?.showSnackBar(
        SnackBar(content: Text(otherNetwork.value!), duration: const Duration(seconds: 10)));
  }

  bool _appReady() {
    final context = rootNavigatorKey.currentContext;
    if (context == null || !context.mounted) return false;
    final path = GoRouter.of(context).routerDelegate.currentConfiguration.uri.path;
    return path.isNotEmpty && path != '/splash' && path != '/';
  }

  void _showApproval(rust_engine.HitlRequest request) {
    final context = rootNavigatorKey.currentContext;
    if (context == null || !context.mounted) return;
    _openId = request.approvalId;
    GoRouter.of(context).push('/hitl/approve', extra: request);
  }

  /// Called by the approval screen when it goes away, answered or not.
  /// The next waiting request, if any, is then shown.
  void approvalClosed(String approvalId) {
    if (_openId != approvalId) return;
    _openId = null;
    unawaited(poll());
  }
}

/// What went wrong in words for the owner. The engine's own sentences are
/// written for them; anything technical becomes [fallback].
String hitlMessage(Object error,
    {String fallback = 'Couldn’t reach your agent. Check your connection and try again.'}) {
  final text = error.toString().split('\n').first.replaceFirst(RegExp(r'^AnyhowException\('), '').trim();
  final sentence = text.endsWith(')') && !text.contains('(') ? text.substring(0, text.length - 1) : text;
  const ours = ['This ', 'Your ', 'The clocks', 'The pairing code', 'The relay is busy', 'The relay closed', 'Pair your agent'];
  return ours.any(sentence.startsWith) ? sentence.replaceAll('`', '') : fallback;
}

enum PushResult { on, denied, failed }

class HitlPairingArgs {
  final String uri;
  final rust_engine.HitlPairingPreview preview;
  HitlPairingArgs(this.uri, this.preview);
}

/// Tells the owner that a request is waiting on the network the app is not on.
@visibleForTesting
String hitlOtherNetworkMessage(String agent, {required bool testnet}) => testnet
    ? '$agent is asking for a mainnet payment. Turn off Testnet Mode in More to see it.'
    : '$agent is asking for a testnet payment. Turn on Testnet Mode in More to see it.';

/// Whether a fetched approval request should be shown now, marking it shown.
///
/// A request for the other network is left unmarked: it appears once the
/// user switches to that network, instead of being dropped until the app
/// next goes to the background.
@visibleForTesting
bool claimHitlRequestForDisplay({
  required String approvalId,
  required String requestNetwork,
  required bool testnet,
  required Set<String> shownIds,
}) {
  if (requestNetwork != (testnet ? 'test' : 'main')) return false;
  return shownIds.add(approvalId);
}
