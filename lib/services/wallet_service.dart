import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/services.dart' show rootBundle;
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart'
    show PanicException;
import 'package:http/http.dart' as http;
import 'app_log.dart';
import 'package:path_provider/path_provider.dart';

import '../appsettings.dart';
import '../coin/coins.dart';
import '../src/rust/api/wallet.dart' as rust_wallet;
import '../src/rust/api/engine_api.dart' as rust_engine;
import '../src/rust/frb_generated.dart';
import 'ironwood_watch_service.dart';
import 'network_privacy.dart';
import 'wallet_birthdays.dart';
import 'wallet_registry.dart';
import 'secure_key_store.dart';
import 'frost_service.dart';
import 'market_venue.dart' show polymarketGammaMarketPassesQuality;

final _log = createLogger();

class WalletBusyException implements Exception {
  @override
  String toString() => 'Wallet is busy (switching). Try again shortly.';
}

/// What the network answered about a transaction the wallet just created.
enum SendBroadcast {
  /// A server accepted it.
  accepted,

  /// No server confirmed receiving it. It may not have left the device.
  unreachable,

  /// A node examined it and refused it.
  rejected,
}

/// A transaction that now exists in the wallet. Its inputs are spent locally
/// whatever [broadcast] says, so it must never be re-created to "retry".
class SendOutcome {
  const SendOutcome(this.txid, this.broadcast,
      {this.resubmits = true, this.detail});
  final String txid;
  final SendBroadcast broadcast;

  /// Sync keeps resubmitting it until it is mined or expires.
  final bool resubmits;

  /// Engine-side reason when not accepted. For logs only.
  final String? detail;
  bool get accepted => broadcast == SendBroadcast.accepted;
}

/// What combining notes would do now. [totalFee] covers every merge.
class CombinePlan {
  const CombinePlan(
      {required this.notes,
      required this.merges,
      required this.notesAfter,
      required this.totalFee});
  final int notes;
  final int merges;
  final int notesAfter;
  final int totalFee;
}

/// The engine stopped unexpectedly while sending. Whether a transaction was
/// created is unknown, so nothing may be assumed either way.
class SendUncertainException implements Exception {
  @override
  String toString() => 'The wallet engine stopped while sending.';
}

/// Singleton service bridging the Dart UI to the Zcash wallet engine
/// (zcash_client_backend + zcash_client_sqlite) via flutter_rust_bridge.
class WalletService {
  WalletService._();
  static final instance = WalletService._();

  /// Toggle for the zcash_client_sqlite engine (always true, legacy stubs remain for FRB compat).
  static const bool useNewEngine = true;

  bool _initialized = false;
  bool get isInitialized => _initialized;

  bool _walletOpen = false;
  bool get isWalletOpen => _walletOpen;

  bool _busy = false;
  bool _confirmingSend = false;
  bool _proposingSend = false;
  int _proposalRevision = 0;
  int get proposalRevision => _proposalRevision;
  bool get isBusy => _busy || _confirmingSend || _proposingSend;

  int _walletGeneration = 0;
  int get walletGeneration => _walletGeneration;

  String? _activeWalletId;
  String? get activeWalletId => _activeWalletId;

  /// Cache of memos keyed by txid, populated by getTransactions().
  /// Used by [accounts.dart] to build the Memos inbox without a second engine call.
  final Map<String, String> _memosByTxid = <String, String>{};
  Map<String, String> get memosByTxid => Map.unmodifiable(_memosByTxid);

  void _checkBusy() {
    if (_busy || _confirmingSend || _proposingSend) throw WalletBusyException();
  }

  // -----------------------------------------------------------------------
  // Init
  // -----------------------------------------------------------------------

  /// Call once at app startup, before any other Rust call.
  Future<void> initRustLib() async {
    if (_initialized) return;
    // Keychain/registry failures must occur before initializing the native
    // singleton, so startup can safely retry without double initialization.
    await FrostService.instance.resumeExplicitDeletions();
    await _ensureSaplingParams();
    await RustLib.init();
    _initialized = true;
  }

  /// Copy Sapling proving parameters from Flutter assets to the Documents
  /// directory so the Rust prover can find them on the filesystem.
  Future<void> _ensureSaplingParams() async {
    final appDir = await getApplicationDocumentsDirectory();
    for (final name in ['sapling-spend.params', 'sapling-output.params']) {
      final file = File('${appDir.path}/$name');
      if (!file.existsSync()) {
        _log.i('[WS] copying $name to ${appDir.path}');
        final data = await rootBundle.load('assets/$name');
        await file.writeAsBytes(data.buffer.asUint8List(), flush: true);
      }
    }
  }

  /// Data directory for a specific wallet.
  Future<String> walletDir({String? walletId, bool? testnet}) async {
    final appDir = await getApplicationDocumentsDirectory();
    final suffix = (testnet ?? isTestnet) ? '_testnet' : '';
    final id = walletId ?? _activeWalletId;
    final dirName =
        id != null ? 'zipher_wallet_$id$suffix' : 'zipher_wallet$suffix';
    final dir = Directory('${appDir.path}/$dirName');
    if (!await dir.exists()) await dir.create(recursive: true);
    return dir.path;
  }

  /// Resolved server URL from saved coin settings (user's preference).
  /// Falls back to the first built-in server if nothing is configured.
  String get serverUrl {
    final resolved = resolveURL(coins[activeCoin.coin], coinSettings);
    if (resolved.isNotEmpty) return resolved;
    final servers = activeCoin.lwd;
    return servers.isNotEmpty ? servers.first.url : 'https://zec.rocks:443';
  }

  /// Lazily-generated per-coin DB encryption key stored in platform keychain.
  Future<String> _getDbCipherKey() async {
    return SecureKeyStore.getOrCreateDbKey(activeCoin.coin);
  }

  rust_wallet.ChainType get _chainType =>
      isTestnet ? rust_wallet.ChainType.testnet : rust_wallet.ChainType.mainnet;

  rust_wallet.ChainType get isTestnetChain => _chainType;

  /// Check if a wallet file exists on disk for a specific wallet ID.
  Future<bool> walletExists({String? walletId, bool? testnet}) async {
    final dir = await walletDir(walletId: walletId, testnet: testnet);
    if (useNewEngine) {
      final dbFile = File('$dir/zipher-data.sqlite');
      return dbFile.existsSync();
    }
    final walletFile = File('$dir/zingo-wallet.dat');
    return walletFile.existsSync();
  }

  // -----------------------------------------------------------------------
  // Multi-wallet lifecycle
  // -----------------------------------------------------------------------

  /// Fetch the latest block height from the server (no wallet needed).
  Future<void> _prepareWalletPrivacy() => NetworkPrivacy.instance.ensureReady(
        serverUrl: serverUrl,
        verifyConnection: () =>
            rust_engine.engineGetLatestBlockHeight(serverUrl: serverUrl),
      );

  Future<int> getLatestBlockHeight() async {
    await _prepareWalletPrivacy();
    if (useNewEngine) {
      return rust_engine.engineGetLatestBlockHeight(serverUrl: serverUrl);
    }
    return rust_wallet.getLatestBlockHeight(
      serverUrl: serverUrl,
      chainType: _chainType,
    );
  }

  /// Create a brand-new wallet. Returns the seed phrase.
  /// Creates a WalletProfile in the registry and stores the seed securely.
  Future<String> createNewWallet(String name) async {
    _checkBusy();
    await _prepareWalletPrivacy();
    _log.i('[WS] createNewWallet "$name" server=$serverUrl');
    final registry = WalletRegistry.instance;
    final profile = await registry.create(name);
    _log.i('[WS] profile created id=${profile.id}');

    int chainHeight = 0;
    try {
      _log.i('[WS] fetching latest block height...');
      chainHeight = await getLatestBlockHeight();
      _log.i('[WS] chain height = $chainHeight');
    } catch (e) {
      _log.w('[WS] failed to get chain height, using 0: $e');
    }

    final dir = await walletDir(walletId: profile.id);
    _log.i('[WS] creating wallet in $dir at height $chainHeight');
    final String seed;
    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      seed = await rust_engine.engineCreateWallet(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        chainHeight: chainHeight,
        dbCipherKey: dbKey,
      );
    } else {
      seed = await rust_wallet.createWallet(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        chainHeight: chainHeight,
      );
    }
    _log.i('[WS] wallet created, seed obtained');

    _walletOpen = true;
    _activeWalletId = profile.id;
    await registry.setActive(profile.id);
    // Store seed ONLY for the network the user is creating on. The
    // previous version also copied to `${profile.id}_testnet`, which
    // meant a mainnet seed was silently reused on testnet — risky given
    // testnet workflows (faucets, screenshots, debug logs) have weaker
    // hygiene. When the user toggles to the other network, they'll get
    // an explicit prompt to create or restore a separate wallet.
    // Audit finding H4 (2026-05-18).
    await SecureKeyStore.storeSeedForWallet(_networkSeedKey(profile.id), seed);
    await _applyFileProtection(dir);
    if (!useNewEngine) await rust_wallet.startSaveTask();
    _log.i('[WS] createNewWallet complete');
    return seed;
  }

  /// Restore a wallet from a seed phrase.
  /// Creates a WalletProfile and stores the seed securely.
  Future<void> restoreWallet(
      String name, String seedPhrase, int birthday) async {
    _checkBusy();
    await _prepareWalletPrivacy();
    _log.i('[WS] restoreWallet "$name" birthday=$birthday server=$serverUrl');
    final registry = WalletRegistry.instance;
    final profile = await registry.create(name);
    _log.i('[WS] profile created id=${profile.id}');

    final dir = await walletDir(walletId: profile.id);
    _log.i('[WS] restoring from seed in $dir ...');
    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      await rust_engine.engineRestoreFromSeed(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        seedPhrase: seedPhrase,
        birthday: birthday,
        dbCipherKey: dbKey,
      );
    } else {
      await rust_wallet.restoreFromSeed(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        seedPhrase: seedPhrase,
        birthday: birthday,
      );
    }
    _log.i('[WS] restoreFromSeed completed');

    _walletOpen = true;
    _activeWalletId = profile.id;
    await registry.setActive(profile.id);
    // Store seed ONLY for the network the user is restoring on. See the
    // mirror comment in createNewWallet for rationale.
    await SecureKeyStore.storeSeedForWallet(
        _networkSeedKey(profile.id), seedPhrase);
    await _applyFileProtection(dir);
    if (!useNewEngine) await rust_wallet.startSaveTask();
    _log.i('[WS] restoreWallet complete');
  }

  /// Restore from a unified full viewing key (watch-only).
  Future<void> restoreWalletFromUfvk(
      String name, String ufvk, int birthday) async {
    _checkBusy();
    await _prepareWalletPrivacy();
    final registry = WalletRegistry.instance;
    final profile = await registry.create(name, watchOnly: true);

    final dir = await walletDir(walletId: profile.id);
    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      await rust_engine.engineRestoreFromUfvk(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        ufvk: ufvk,
        birthday: birthday,
        dbCipherKey: dbKey,
      );
    } else {
      await rust_wallet.restoreFromUfvk(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        ufvk: ufvk,
        birthday: birthday,
      );
    }

    _walletOpen = true;
    _activeWalletId = profile.id;
    await registry.setActive(profile.id);
    await _applyFileProtection(dir);
    if (!useNewEngine) await rust_wallet.startSaveTask();
  }

  Future<String> importFrostUfvkWallet(
      String name, String ufvk, int birthday) async {
    await restoreWalletFromUfvk(name, ufvk, birthday);
    final id = _activeWalletId;
    if (id == null)
      throw Exception('FROST wallet import did not set active wallet');
    return _networkSeedKey(id);
  }

  /// Create a real Orchard-only FROST wallet locally and import its UFVK as a
  /// watch-only account. The phone stores only participant #1's FROST share;
  /// spending requires at least one co-signer share through the approval flow.
  Future<FrostRelayWalletResult> createFrostWallet(
      String name, int birthday) async {
    _checkBusy();
    await _prepareWalletPrivacy();
    final registry = WalletRegistry.instance;
    final profile = await registry.create(name, watchOnly: true);
    final dir = await walletDir(walletId: profile.id);
    final dkg = await FrostService.instance.createLocal2Of3View(
      chainType: _chainType,
    );

    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      await rust_engine.engineRestoreFromUfvk(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        ufvk: dkg.view.ufvk,
        birthday: birthday,
        dbCipherKey: dbKey,
      );
    } else {
      await rust_wallet.restoreFromUfvk(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        ufvk: dkg.view.ufvk,
        birthday: birthday,
      );
    }

    _walletOpen = true;
    _activeWalletId = profile.id;
    await registry.setActive(profile.id);
    await _applyFileProtection(dir);

    final key = _networkSeedKey(profile.id);
    await FrostService.instance.storeWalletShare(
      walletId: key,
      keyPackage: dkg.participant1.keyPackage,
      metadata: FrostWalletMetadata(
        walletId: key,
        label: name,
        relay: FrostService.defaultRelay,
        threshold: 2,
        participants: 3,
        participantId: dkg.participant1.participantId,
        publicKeyPackage: dkg.participant1.publicKeyPackage,
        groupPublicKeyHex: dkg.participant1.groupPublicKeyHex,
        participantLabels: const ['This device', 'Co-signer 2', 'Backup'],
      ),
    );
    if (!useNewEngine) await rust_wallet.startSaveTask();
    return FrostRelayWalletResult(
      address: dkg.view.address,
      walletId: key,
      backupKeyPackage: dkg.participant3.keyPackage,
    );
  }

  /// Open an existing wallet by profile ID.
  Future<void> openWalletById(String walletId) async {
    _checkBusy();
    await _openWalletByIdInternal(walletId);
  }

  Future<void> _openWalletByIdInternal(String walletId) async {
    await _prepareWalletPrivacy();
    _walletGeneration++;
    _memosByTxid.clear();
    final dir = await walletDir(walletId: walletId);
    _log.i('[WS] openWalletById $walletId dir=$dir server=$serverUrl');
    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      await rust_engine.engineOpenWallet(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        dbCipherKey: dbKey,
      );
      await _registerInactiveWallets(walletId);
      try {
        await WalletBirthdays.remember(
            _networkSeedKey(walletId), await rust_engine.engineGetBirthday());
      } catch (e) {
        _log.w('[WS] could not record wallet birthday: $e');
      }
    } else {
      await rust_wallet.openWallet(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
      );
    }
    _walletOpen = true;
    _activeWalletId = walletId;
    await WalletRegistry.instance.setActive(walletId);
    if (!useNewEngine) await rust_wallet.startSaveTask();
    _log.i('[WS] openWalletById complete');
    // Notify Ironwood service that engine is ready (deferred Tor + migration start)
    await IronwoodWatchService.instance.onWalletReady();
  }

  /// Switch from the current wallet to another.
  /// Handles the full close-save-open lifecycle with busy locking.
  /// If the target wallet doesn't exist on the current network (e.g. testnet),
  /// a fresh wallet is auto-created with an independent seed.
  Future<void> switchWallet(String targetWalletId) async {
    _checkBusy();
    _log.i('[WS] switchWallet from=$_activeWalletId to=$targetWalletId');
    if (_activeWalletId == targetWalletId && _walletOpen) return;
    // Claim the lock before the first await: a second tap arriving during
    // the privacy check must fail fast instead of running a second switch.
    _busy = true;
    try {
      await _prepareWalletPrivacy();
      if (_walletOpen) {
        _log.i('[WS] closing current wallet...');
        await _snapshotAndClose();
        _log.i('[WS] current wallet closed');
      }

      await Future.delayed(const Duration(milliseconds: 100));

      final exists = await walletExists(walletId: targetWalletId);
      if (exists) {
        final hasSeed = await hasSeedForCurrentNetwork(targetWalletId);
        if (!hasSeed) {
          _log.w('[WS] wallet DB exists but seed missing from keychain — '
              'opening as-is (may be watch-only)');
        }
      } else {
        final hasSeed = await hasSeedForCurrentNetwork(targetWalletId);
        if (hasSeed) {
          _log.i('[WS] seed found but no DB — restoring wallet...');
          final seed = await SecureKeyStore.getSeedForWallet(
              _networkSeedKey(targetWalletId));
          if (seed != null) {
            final dir = await walletDir(walletId: targetWalletId);
            final dbKey = await _getDbCipherKey();
            final birthday = await WalletBirthdays.forRestore(
                _networkSeedKey(targetWalletId));
            _log.i('[WS] restoring from height $birthday (0 = full history)');
            await rust_engine.engineRestoreFromSeed(
              dataDir: dir,
              serverUrl: serverUrl,
              chainType: _chainType,
              seedPhrase: seed,
              birthday: birthday,
              dbCipherKey: dbKey,
            );
            await rust_engine.engineCloseWallet();
          }
        } else {
          _log.i('[WS] no wallet or seed — creating fresh wallet');
          await createNetworkWalletForProfile(targetWalletId);
        }
      }

      await _openWalletByIdInternal(targetWalletId);
      _log.i('[WS] switchWallet complete');
    } finally {
      _busy = false;
    }
  }

  /// Restore a wallet by ID using its seed from the Keychain, then open it.
  /// Used for DB recovery after schema migration failures.
  Future<void> restoreAndOpenWalletById(String walletId) async {
    await _prepareWalletPrivacy();
    final seed =
        await SecureKeyStore.getSeedForWallet(networkSeedKey(walletId));
    if (seed == null || seed.isEmpty) {
      throw Exception('No seed found in Keychain for wallet $walletId');
    }
    final dir = await walletDir(walletId: walletId);
    final dbKey = await _getDbCipherKey();
    final birthday =
        await WalletBirthdays.forRestore(networkSeedKey(walletId));
    _log.i('[WS] restoreAndOpen: restoring from height $birthday '
        '(0 = full history)');
    await rust_engine.engineRestoreFromSeed(
      dataDir: dir,
      serverUrl: serverUrl,
      chainType: _chainType,
      seedPhrase: seed,
      birthday: birthday,
      dbCipherKey: dbKey,
    );
    await rust_engine.engineCloseWallet();
    await _openWalletByIdInternal(walletId);
  }

  /// Delete a wallet: close if active, remove files, remove from registry.
  Future<void> deleteWalletById(String walletId) async {
    _checkBusy();
    _busy = true;
    try {
      if (_activeWalletId == walletId && _walletOpen) {
        await closeWallet();
      }

      // Delete signing material before removing the registry entry, so a failed
      // keychain deletion remains visible and retryable.
      await FrostService.instance.queueWalletDeletion(walletId);
      await FrostService.instance.resumeExplicitDeletions();

      // Remove wallet files
      final mainDir = await walletDir(walletId: walletId, testnet: false);
      final testDir = await walletDir(walletId: walletId, testnet: true);
      await _deleteDirectory(mainDir);
      await _deleteDirectory(testDir);

      // Remove seed from secure storage. We have to delete BOTH the mainnet
      // key (`walletId`) AND the testnet key (`${walletId}_testnet`); they
      // are stored separately, and the previous version only cleared the
      // mainnet entry which left testnet seed material behind after a
      // user deleted the wallet. Audit finding H5 (2026-05-18).
      await SecureKeyStore.deleteSeedForWallet(walletId);
      await SecureKeyStore.deleteSeedForWallet('${walletId}_testnet');
      await WalletBirthdays.forget(walletId);
      await WalletBirthdays.forget('${walletId}_testnet');

      // Remove from registry
      await WalletRegistry.instance.delete(walletId);

      if (_activeWalletId == walletId) {
        _activeWalletId = null;
        _walletOpen = false;
      }
    } finally {
      _busy = false;
    }
  }

  Future<void> _deleteDirectory(String path) async {
    final dir = Directory(path);
    if (await dir.exists()) {
      await dir.delete(recursive: true);
    }
  }

  /// Snapshot current balance into registry and close.
  Future<void> _snapshotAndClose() async {
    if (_activeWalletId != null && _walletOpen) {
      _log.i('[WS] _snapshotAndClose activeId=$_activeWalletId');

      try {
        final balance = useNewEngine
            ? await rust_engine.engineGetWalletBalance()
            : await rust_wallet.getWalletBalance();
        final confirmed = balance.totalTransparent.toInt() +
            balance.totalSapling.toInt() +
            balance.totalOrchard.toInt() +
            balance.totalIronwood.toInt();
        await WalletRegistry.instance.updateSnapshot(
          _activeWalletId!,
          balance: confirmed,
          testnet: isTestnet,
        );
      } catch (e) {
        _log.w('[WS] snapshot failed (sync may be running): $e');
      }

      await closeWallet();
    }
  }

  /// Snapshot balance after sync (call this after sync completion).
  Future<void> snapshotAfterSync() async {
    final generation = _walletGeneration;
    final walletId = _activeWalletId;
    final network = isTestnet;
    if (walletId == null || !_walletOpen) return;
    try {
      final balance = useNewEngine
          ? await rust_engine.engineGetWalletBalance()
          : await rust_wallet.getWalletBalance();
      if (!_walletOpen ||
          _activeWalletId != walletId ||
          isTestnet != network ||
          generation != _walletGeneration) return;
      final confirmed = balance.totalTransparent.toInt() +
          balance.totalSapling.toInt() +
          balance.totalOrchard.toInt() +
          balance.totalIronwood.toInt();
      await WalletRegistry.instance.updateSnapshot(
        walletId,
        balance: confirmed,
        testnet: network,
      );
    } catch (_) {}
  }

  // -----------------------------------------------------------------------
  // Legacy wallet lifecycle (kept for migration & backward compat)
  // -----------------------------------------------------------------------

  /// Legacy: create wallet without registry (used during migration).
  Future<String> createWallet({int? chainHeight}) async {
    _checkBusy();
    await _prepareWalletPrivacy();
    final dir = await walletDir();
    final height = chainHeight ?? 0;
    final String seed;
    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      seed = await rust_engine.engineCreateWallet(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        chainHeight: height,
        dbCipherKey: dbKey,
      );
    } else {
      seed = await rust_wallet.createWallet(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        chainHeight: height,
      );
    }
    _walletOpen = true;
    await _applyFileProtection(dir);
    if (!useNewEngine) await rust_wallet.startSaveTask();
    return seed;
  }

  /// Legacy: restore from seed without registry.
  Future<void> restoreFromSeed(String seedPhrase, int birthday) async {
    _checkBusy();
    await _prepareWalletPrivacy();
    final dir = await walletDir();
    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      await rust_engine.engineRestoreFromSeed(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        seedPhrase: seedPhrase,
        birthday: birthday,
        dbCipherKey: dbKey,
      );
    } else {
      await rust_wallet.restoreFromSeed(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        seedPhrase: seedPhrase,
        birthday: birthday,
      );
    }
    _walletOpen = true;
    await _applyFileProtection(dir);
    if (!useNewEngine) await rust_wallet.startSaveTask();
  }

  /// Legacy: restore from UFVK without registry.
  Future<void> restoreFromUfvk(String ufvk, int birthday) async {
    _checkBusy();
    await _prepareWalletPrivacy();
    final dir = await walletDir();
    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      await rust_engine.engineRestoreFromUfvk(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        ufvk: ufvk,
        birthday: birthday,
        dbCipherKey: dbKey,
      );
    } else {
      await rust_wallet.restoreFromUfvk(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        ufvk: ufvk,
        birthday: birthday,
      );
    }
    _walletOpen = true;
    await _applyFileProtection(dir);
    if (!useNewEngine) await rust_wallet.startSaveTask();
  }

  /// Legacy: open wallet without specifying ID.
  Future<void> openWallet() async {
    _checkBusy();
    await _prepareWalletPrivacy();
    final dir = await walletDir();
    if (useNewEngine) {
      final dbKey = await _getDbCipherKey();
      await rust_engine.engineOpenWallet(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
        dbCipherKey: dbKey,
      );
    } else {
      await rust_wallet.openWallet(
        dataDir: dir,
        serverUrl: serverUrl,
        chainType: _chainType,
      );
    }
    _walletOpen = true;
    if (!useNewEngine) await rust_wallet.startSaveTask();
    await IronwoodWatchService.instance.onWalletReady();
  }

  Future<void> closeWallet() async {
    if (_confirmingSend || _proposingSend) throw WalletBusyException();
    IronwoodWatchService.instance.stop();
    _walletGeneration++;
    _memosByTxid.clear();
    final closingId = _activeWalletId;
    _log.i('[WS] closeWallet (activeId=$closingId)');
    final sw = Stopwatch()..start();
    try {
      if (useNewEngine) {
        await rust_engine.engineCloseWallet();
      } else {
        await rust_wallet.closeWallet();
      }
    } catch (e) {
      _log.w('[WS] closeWallet error (proceeding anyway): $e');
    }
    sw.stop();
    NetworkPrivacy.instance.invalidateWallet();
    _walletOpen = false;
    _log.i('[WS] closeWallet done in ${sw.elapsedMilliseconds}ms');
  }

  /// Create a fresh wallet for the current network (e.g. testnet) under an
  /// existing WalletProfile.  Uses a brand-new seed so that testnet keys are
  /// completely independent of mainnet — preventing accidental seed leakage.
  Future<void> createNetworkWalletForProfile(String walletId) async {
    final profile = await WalletRegistry.instance.getById(walletId);
    if (profile?.isWatchOnly ?? false) {
      // A shared or watch-only wallet must not silently gain a seed.
      throw StateError(
          'Wallet $walletId is watch-only and has no wallet on this network');
    }
    await _prepareWalletPrivacy();
    final dir = await walletDir(walletId: walletId);
    final height = await getLatestBlockHeight();
    if (height <= 0) {
      throw Exception(
          'Cannot create wallet: server returned invalid chain height ($height)');
    }
    _log.i(
        '[WS] creating fresh network wallet for $walletId in $dir at height $height');
    final dbKey = await _getDbCipherKey();
    final seed = await rust_engine.engineCreateWallet(
      dataDir: dir,
      serverUrl: serverUrl,
      chainType: _chainType,
      chainHeight: height,
      dbCipherKey: dbKey,
    );
    await SecureKeyStore.storeSeedForWallet(_networkSeedKey(walletId), seed);
    await WalletBirthdays.remember(_networkSeedKey(walletId), height);
    await rust_engine.engineCloseWallet();
    _log.i(
        '[WS] network wallet created (independent seed), ready for openWalletById');
  }

  /// Returns the SecureKeyStore key for the active network's seed.
  /// Mainnet uses the wallet UUID directly; testnet appends '_testnet'
  /// so the two seeds are never confused.
  String networkSeedKey(String walletId) =>
      isTestnet ? '${walletId}_testnet' : walletId;

  // Internal alias for backward compat within this file
  String _networkSeedKey(String walletId) => networkSeedKey(walletId);

  /// One-time migration check: scan all registered wallets and detect any
  /// where the mainnet and testnet seed slots contain identical seeds.
  /// Older versions of [createNewWallet] / [restoreWallet] copied the
  /// seed to both slots; the fix above stops doing that for new wallets
  /// but doesn't retroactively clean up existing installs. Returns a
  /// list of wallet IDs that share seeds across networks. Callers can
  /// surface this in onboarding / settings to prompt rotation.
  /// Audit finding H4 (2026-05-18).
  Future<List<String>> walletsWithSharedMainnetTestnetSeed() async {
    final shared = <String>[];
    final wallets = await WalletRegistry.instance.getAll();
    for (final w in wallets) {
      try {
        final mainnet = await SecureKeyStore.getSeedForWallet(w.id);
        final testnet =
            await SecureKeyStore.getSeedForWallet('${w.id}_testnet');
        if (mainnet != null && testnet != null && mainnet == testnet) {
          shared.add(w.id);
          _log.w('[WS] wallet ${w.id} has identical mainnet+testnet seed '
              '(pre-2026-05 install). Consider rotating the testnet seed.');
        }
      } catch (_) {
        // Best-effort scan; ignore lookup failures.
      }
    }
    return shared;
  }

  /// Whether a seed exists in SecureKeyStore for [walletId] on the current network.
  Future<bool> hasSeedForCurrentNetwork(String walletId) =>
      SecureKeyStore.hasSeedForWallet(_networkSeedKey(walletId));

  /// Delete a wallet's on-disk data for the current network without touching
  /// the engine state. Used to clean up seedless testnet wallets.
  Future<void> deleteWalletDir({required String walletId}) async {
    final dir = await walletDir(walletId: walletId);
    final d = Directory(dir);
    if (await d.exists()) {
      await d.delete(recursive: true);
      _log.i('[WS] deleted wallet dir: $dir');
    }
  }

  /// Delete wallet data from disk. Must call closeWallet() first.
  Future<void> deleteWallet() async {
    final dir = await walletDir();
    if (useNewEngine) {
      await rust_engine.engineDeleteWalletData(dataDir: dir);
    } else {
      await rust_wallet.deleteWalletData(dataDir: dir);
    }
  }

  // -----------------------------------------------------------------------
  // iOS Data Protection
  // -----------------------------------------------------------------------

  Future<void> _applyFileProtection(String dirPath) async {
    if (!Platform.isIOS && !Platform.isMacOS) return;
    try {
      await Process.run('xattr', [
        '-w',
        'com.apple.metadata:com_apple_backup_excludeItem',
        'com.apple.MobileBackup',
        dirPath,
      ]);
    } catch (_) {}
  }

  // -----------------------------------------------------------------------
  // Background sync — register inactive wallets
  // -----------------------------------------------------------------------

  /// Register all wallets except [activeId] so the Rust sync engine
  /// can sync them in the background after the active wallet catches up.
  Future<void> _registerInactiveWallets(String activeId) async {
    try {
      await rust_engine.engineClearInactiveWallets();
      final profiles = await WalletRegistry.instance.getAll();
      for (final p in profiles) {
        if (p.id == activeId) continue;
        final dir = await walletDir(walletId: p.id);
        await rust_engine.engineRegisterInactiveWallet(dataDir: dir);
      }
    } catch (e) {
      _log.w('[WS] failed to register inactive wallets: $e');
    }
  }

  // -----------------------------------------------------------------------
  // Sync
  // -----------------------------------------------------------------------

  Future<void> startSync() async {
    await _prepareWalletPrivacy();
    _checkBusy();
    if (useNewEngine) {
      await rust_engine.engineStartSync();
      return;
    }
    await rust_wallet.startSync();
  }

  Future<void> stopSync() async {
    if (useNewEngine) {
      await rust_engine.engineStopSync();
      return;
    }
    await rust_wallet.stopSync();
  }

  /// Trigger a full rescan from the wallet's birthday height.
  /// Stops sync, truncates the DB, and restarts.
  Future<void> rescanFromBirthday() async {
    _checkBusy();
    if (useNewEngine) {
      await rust_engine.engineRescanFromBirthday();
      return;
    }
    await rust_wallet.rescanWallet();
  }

  Future<rust_wallet.SyncStatusInfo> getSyncStatus() async {
    if (useNewEngine) {
      final p = await rust_engine.engineGetSyncProgress();
      final mode = p.isSyncing ? 'syncing' : 'idle';
      return rust_wallet.SyncStatusInfo(mode: mode);
    }
    return rust_wallet.getSyncStatus();
  }

  /// New engine sync progress (richer type, available regardless of toggle).
  Future<rust_engine.EngineSyncProgress> getEngineSyncProgress() async {
    return rust_engine.engineGetSyncProgress();
  }

  Stream<rust_engine.EngineSyncEvent> syncEvents() {
    if (useNewEngine) {
      return rust_engine.engineSyncEvents();
    }
    return const Stream<rust_engine.EngineSyncEvent>.empty();
  }

  // -----------------------------------------------------------------------
  // Balance
  // -----------------------------------------------------------------------

  Future<rust_wallet.WalletBalance> getBalance() async {
    _checkBusy();
    if (useNewEngine) {
      return rust_engine.engineGetWalletBalance();
    }
    return rust_wallet.getWalletBalance();
  }

  /// Like [getBalance] but returns an all-zero balance (instead of throwing)
  /// when the engine has no wallet summary yet (fresh wallet open / mid-init).
  ///
  /// Use this in wallet/account-switch flows where "balance not ready" is a
  /// normal startup state — the next sync poll will fill in the real value.
  /// **Do not** use this in the polling balance refresh; there we want the
  /// thrown error so [ActiveAccount2.updateBalance] preserves the previous
  /// (last known good) balance instead of overwriting with zero.
  Future<rust_wallet.WalletBalance> getBalanceOrZero() async {
    try {
      return await getBalance();
    } catch (e) {
      _log.w('[WalletService] getBalance failed during init, '
          'falling back to zero: $e');
      return rust_wallet.WalletBalance.default_();
    }
  }

  // -----------------------------------------------------------------------
  // Addresses
  // -----------------------------------------------------------------------

  Future<List<rust_wallet.AddressInfo>> getAddresses() async {
    _checkBusy();
    if (useNewEngine) {
      return rust_engine.engineGetAddresses();
    }
    return rust_wallet.getAddresses();
  }

  /// A fresh shielded-only unified address for receiving. Every call returns
  /// a new diversified address of the same account, so payers cannot link
  /// payments to each other; all of them keep receiving.
  Future<String> nextShieldedAddress() async {
    _checkBusy();
    final info = await rust_engine.engineNextShieldedAddress();
    if (info.hasTransparent) {
      throw StateError('Receive address must not have a transparent receiver');
    }
    return info.address;
  }

  Future<List<String>> getTransparentAddresses() async {
    _checkBusy();
    if (useNewEngine) {
      return rust_engine.engineGetTransparentAddresses();
    }
    return rust_wallet.getTransparentAddresses();
  }

  // -----------------------------------------------------------------------
  // Transactions
  // -----------------------------------------------------------------------

  Future<List<rust_wallet.TransactionRecord>> getTransactions() async {
    _checkBusy();
    if (useNewEngine) {
      final generation = _walletGeneration;
      final engineTxs = await rust_engine.engineGetTransactions();
      if (generation != _walletGeneration || isBusy)
        throw WalletBusyException();
      _memosByTxid.clear();
      for (final etx in engineTxs) {
        final m = etx.memo;
        if (m != null && m.isNotEmpty) {
          _memosByTxid[etx.txid] = m;
        }
      }
      return engineTxs.map((etx) {
        final v = etx.value.toInt();
        // An expired row is terminal: the engine only reports it once the
        // chain is past the height at which it could still be mined, so a
        // fresh send can never be in this state and needs no grace period.
        final status = etx.expiredUnmined
            ? 'expired'
            : etx.height > 0
                ? 'confirmed'
                : 'pending';
        return rust_wallet.TransactionRecord(
          txid: etx.txid,
          height: etx.height,
          timestamp: BigInt.from(etx.timestamp),
          value: etx.value,
          kind: etx.kind,
          fee: etx.fee,
          status: status,
          rawValue: BigInt.from(v < 0 ? -v : v),
        );
      }).toList();
    }
    return rust_wallet.getTransactions();
  }

  Future<List<rust_wallet.ValueTransferRecord>> getValueTransfers() async {
    _checkBusy();
    return rust_wallet.getValueTransfers();
  }

  Future<List<rust_wallet.ValueTransferRecord>> getMessages({
    String? filter,
  }) async {
    _checkBusy();
    return rust_wallet.getMessages(filter: filter);
  }

  Future<List<rust_wallet.TransactionRecord>> getPendingTransactions() async {
    _checkBusy();
    final all = await getTransactions();
    return all.where((tx) => tx.status == 'pending').toList();
  }

  Future<void> enhanceTransaction(String txid) async {
    if (useNewEngine) {
      await rust_engine.engineEnhanceTransaction(txid: txid);
    }
  }

  // -----------------------------------------------------------------------
  // Send
  // -----------------------------------------------------------------------

  /// Ask the proposal engine for the exact maximum sendable amount to [address],
  /// accounting for the real ZIP-317 fee instead of guessing.
  Future<int> getMaxSendable(String address) async {
    final result = await rust_engine.engineGetMaxSendable(address: address);
    return result.toInt();
  }

  /// Step 1: Create a proposal and return exact fee info.
  /// When [isMax] is true, [amount] is ignored and the SDK computes the max.
  /// When [priority] is true, a 10x standard marginal fee is applied; confirmation time is not guaranteed.
  Future<({int sendAmount, int fee, bool isExact})> proposeSend(
    String address,
    int amount, {
    String? memo,
    bool isMax = false,
    bool priority = false,
  }) async {
    _checkBusy();
    if (!isMax && (amount <= 0 || amount > 2100000000000000)) {
      throw ArgumentError('Enter a positive ZEC amount within supply.');
    }
    // Invalidate old review cards even if the new proposal fails.
    _proposalRevision++;
    _proposingSend = true;
    try {
      final result = await rust_engine.engineProposeSend(
        address: address,
        amount: BigInt.from(amount),
        memo: memo,
        isMax: isMax,
        priority: priority,
      );
      return (
        sendAmount: result.sendAmount.toInt(),
        fee: result.fee.toInt(),
        isExact: result.isExact,
      );
    } finally {
      _proposingSend = false;
    }
  }

  /// Spendable Ironwood notes. Reads the wallet only, never the network.
  Future<int> spendableNoteCount() => rust_engine.engineSpendableNoteCount();

  /// What combining notes would do now, and the fee for all of it.
  Future<CombinePlan> combinePlan() async {
    _checkBusy();
    final plan = await rust_engine.engineCombinePlan();
    return CombinePlan(
      notes: plan.notes,
      merges: plan.merges,
      notesAfter: plan.notesAfter,
      totalFee: plan.totalFee.toInt(),
    );
  }

  /// Leaves the next merge pending for [confirmSendDetailed] and returns its
  /// fee, at most [maxFee]. Null when nothing is left to combine for that.
  Future<int?> proposeCombine(int maxFee) async {
    _checkBusy();
    _proposalRevision++;
    _proposingSend = true;
    try {
      final merge = await rust_engine.engineProposeCombine(maxFee: BigInt.from(maxFee));
      return merge?.fee.toInt();
    } finally {
      _proposingSend = false;
    }
  }

  /// Step 2: Confirm and broadcast the previously proposed transaction.
  /// Returns only when a server accepted it; a failed broadcast is an error
  /// and is not resubmitted, so callers may safely ask the user to retry.
  Future<String> confirmSend(
          {int? expectedRevision,
          String? expectedWalletId,
          bool? expectedTestnet}) =>
      _confirm(
          expectedRevision,
          expectedWalletId,
          expectedTestnet,
          (seed) => rust_engine.engineConfirmSend(seedPhrase: seed));

  /// Step 2 with an explicit outcome, for flows that never retry blindly. An
  /// error means nothing was created ([SendUncertainException] excepted). Once
  /// created, the transaction is saved for resubmission and the outcome says
  /// what the network answered.
  Future<SendOutcome> confirmSendDetailed(
          {required int expectedRevision,
          required String? expectedWalletId,
          required bool expectedTestnet}) =>
      _confirm(expectedRevision, expectedWalletId, expectedTestnet,
          (seed) async {
        final rust_engine.EngineSendOutcome result;
        try {
          result =
              await rust_engine.engineConfirmSendDetailed(seedPhrase: seed);
        } on PanicException {
          throw SendUncertainException();
        }
        return SendOutcome(
            result.txid,
            switch (result.status) {
              rust_engine.EngineBroadcastStatus.accepted =>
                SendBroadcast.accepted,
              rust_engine.EngineBroadcastStatus.unreachable =>
                SendBroadcast.unreachable,
              rust_engine.EngineBroadcastStatus.rejected =>
                SendBroadcast.rejected,
            },
            resubmits: result.resubmits,
            detail: result.detail);
      });

  Future<T> _confirm<T>(int? expectedRevision, String? expectedWalletId,
      bool? expectedTestnet, Future<T> Function(String seed) send) async {
    _checkBusy();
    final signingWalletId = _activeWalletId;
    final signingTestnet = isTestnet;
    if (expectedRevision == null ||
        expectedWalletId == null ||
        expectedTestnet == null) {
      throw StateError(
          'A bound transaction review is required before signing.');
    }
    if ((expectedRevision != _proposalRevision) ||
        (expectedWalletId != _activeWalletId) ||
        (expectedTestnet != isTestnet)) {
      throw StateError(
          'Wallet or transaction changed. Review the transaction again.');
    }
    _confirmingSend = true;
    try {
      if (await isActiveFrostWallet()) {
        throw Exception(
          'This is a shared wallet. Use the FROST approval flow so co-signers can review and approve the transaction.',
        );
      }
      final seed = await _getSeedForSend();
      if (signingWalletId != _activeWalletId || signingTestnet != isTestnet) {
        throw StateError('Wallet changed before signing. Review again.');
      }
      return await send(seed);
    } finally {
      _confirmingSend = false;
      _proposalRevision++;
    }
  }

  Future<rust_engine.IronwoodSdkPlan> planMigration() =>
      _exclusivePayment(() async =>
          rust_engine.engineIronwoodSdkPlan(seedPhrase: await _paymentSeed()));

  Future<rust_engine.IronwoodSdkProgress> tickMigration() =>
      _exclusivePayment(() async =>
          rust_engine.engineIronwoodSdkTick(seedPhrase: await _paymentSeed()));

  Future<void> cancelMigration() {
    final generation = _walletGeneration;
    return _exclusivePayment(() async {
      if (!_walletOpen || generation != _walletGeneration) {
        throw StateError('Wallet changed during migration.');
      }
      await rust_engine.engineIronwoodSdkCancel();
      if (generation != _walletGeneration) {
        throw StateError('Wallet changed during migration.');
      }
    });
  }

  Future<rust_engine.IronwoodSdkProgress> commitMigration({
    required int expectedRevision,
    required String expectedWalletId,
    required bool expectedTestnet,
  }) {
    if (expectedRevision != _proposalRevision ||
        expectedWalletId != _activeWalletId ||
        expectedTestnet != isTestnet) {
      throw StateError('Wallet or migration changed. Review the plan again.');
    }
    return _exclusivePayment(() async =>
        rust_engine.engineIronwoodSdkCommit(seedPhrase: await _paymentSeed()));
  }

  Future<bool> isActiveFrostWallet() async {
    final id = _activeWalletId;
    if (id == null) return false;
    final key = _networkSeedKey(id);
    return FrostService.instance.loadMetadata(key).then((m) => m != null);
  }

  String activeFrostWalletKey() {
    final id = _activeWalletId;
    if (id == null) throw Exception('No active wallet');
    return _networkSeedKey(id);
  }

  /// Converts the pending send proposal into a proved PCZT and returns the
  /// FROST signing request. This path does not read seed material.
  Future<FrostPcztSigningBundle> prepareFrostSendForApproval() async {
    if (!await isActiveFrostWallet()) {
      throw Exception('Active wallet is not a FROST shared wallet');
    }
    return FrostService.instance.createPcztSigningRequest();
  }

  Future<String> storeFrostSignedPczt(Uint8List signedPczt) {
    return FrostService.instance.storeSignedPczt(signedPczt);
  }

  /// Reserve the payment path before any asynchronous key access. Direct send
  /// and shielding must invalidate chat reviews just like a replacement proposal.
  Future<T> _exclusivePayment<T>(Future<T> Function() action) async {
    _checkBusy();
    _confirmingSend = true;
    _proposalRevision++;
    try {
      return await action();
    } finally {
      _confirmingSend = false;
      _proposalRevision++;
    }
  }

  Future<String> _paymentSeed() async {
    final walletId = _activeWalletId;
    final network = isTestnet;
    final generation = _walletGeneration;
    if (await isActiveFrostWallet()) {
      throw StateError('Shared wallets require the FROST approval flow.');
    }
    final seed = await _getSeedForSend();
    if (_activeWalletId != walletId ||
        network != isTestnet ||
        generation != _walletGeneration) {
      throw StateError('Wallet changed before signing. Review again.');
    }
    return seed;
  }

  Future<String> send(List<rust_wallet.PaymentRecipient> recipients) async {
    if (recipients.isEmpty || (useNewEngine && recipients.length != 1)) {
      throw ArgumentError('This payment path requires exactly one recipient.');
    }
    return _exclusivePayment(() async {
      if (useNewEngine) {
        final r = recipients.single;
        final seed = await _paymentSeed();
        return rust_engine.engineSendPayment(
            seedPhrase: seed,
            address: r.address,
            amount: r.amount,
            memo: r.memo);
      }
      return rust_wallet.sendPayment(recipients: recipients);
    });
  }

  Future<String> sendFromAccount(
          int accountIndex, List<rust_wallet.PaymentRecipient> recipients) =>
      _exclusivePayment(() => rust_wallet.sendFromAccount(
          accountIndex: accountIndex, recipients: recipients));

  Future<String> shieldFunds({
    required String expectedWalletId,
    required bool expectedTestnet,
    required int expectedGeneration,
  }) {
    if (!_walletOpen ||
        expectedWalletId != _activeWalletId ||
        expectedTestnet != isTestnet ||
        expectedGeneration != _walletGeneration) {
      throw StateError('Wallet changed. Review shielding again.');
    }
    return _exclusivePayment(() async {
      if (useNewEngine) {
        final seed = await _paymentSeed();
        return rust_engine.engineShieldFunds(seedPhrase: seed);
      }
      return rust_wallet.shieldFunds();
    });
  }

  /// Converts the pending transparent -> shielded flow into a proved PCZT for
  /// threshold approval. This path does not read seed material.
  Future<FrostPcztSigningBundle> prepareFrostShieldForApproval() async {
    if (!await isActiveFrostWallet()) {
      throw Exception('Active wallet is not a FROST shared wallet');
    }
    return FrostService.instance.createShieldPcztSigningRequest();
  }

  Future<String> _getSeedForSend() async {
    if (_activeWalletId == null) throw Exception('No active wallet');
    final key = _networkSeedKey(_activeWalletId!);
    final seed = await SecureKeyStore.getSeedForWallet(key);
    if (seed == null) throw Exception('Seed not found in secure storage');
    return seed;
  }

  Future<String> shieldAccount(int accountIndex) => _exclusivePayment(
      () => rust_wallet.shieldAccount(accountIndex: accountIndex));

  // -----------------------------------------------------------------------
  // Multi-account (within a single wallet)
  // -----------------------------------------------------------------------

  Future<int> createAccount() async {
    _checkBusy();
    return rust_wallet.createAccount();
  }

  Future<int> getAccountCount() async {
    _checkBusy();
    return rust_wallet.getAccountCount();
  }

  Future<rust_wallet.WalletBalance> getAccountBalance(int accountIndex) async {
    _checkBusy();
    return rust_wallet.getAccountBalance(accountIndex: accountIndex);
  }

  // -----------------------------------------------------------------------
  // Diversified addresses
  // -----------------------------------------------------------------------

  Future<String> generateDiversifiedAddress({
    int accountIndex = 0,
    bool includeOrchard = true,
    bool includeSapling = true,
  }) async {
    _checkBusy();
    return rust_wallet.generateDiversifiedAddress(
      accountIndex: accountIndex,
      includeOrchard: includeOrchard,
      includeSapling: includeSapling,
    );
  }

  // -----------------------------------------------------------------------
  // Validation
  // -----------------------------------------------------------------------

  Future<rust_wallet.AddressValidation> validateAddress(String address) async {
    if (useNewEngine) {
      return rust_engine.engineValidateAddress(address: address);
    }
    return rust_wallet.validateAddress(address: address);
  }

  Future<bool> validateSeed(String seed) async {
    if (useNewEngine) {
      return rust_engine.engineValidateSeed(seed: seed);
    }
    return rust_wallet.validateSeed(seed: seed);
  }

  // -----------------------------------------------------------------------
  // Backup / Export
  // -----------------------------------------------------------------------

  Future<String?> getSeedPhrase() async {
    _checkBusy();
    if (useNewEngine) {
      if (_activeWalletId == null) return null;
      return SecureKeyStore.getSeedForWallet(_networkSeedKey(_activeWalletId!));
    }
    return rust_wallet.getSeedPhrase();
  }

  Future<int> getBirthday() async {
    _checkBusy();
    if (useNewEngine) {
      return rust_engine.engineGetBirthday();
    }
    return rust_wallet.getBirthday();
  }

  Future<int> getWalletSyncedHeight() async {
    _checkBusy();
    if (useNewEngine) {
      return rust_engine.engineGetWalletSyncedHeight();
    }
    return rust_wallet.getWalletSyncedHeight();
  }

  Future<String?> exportUfvk() async {
    _checkBusy();
    if (useNewEngine) {
      return rust_engine.engineExportUfvk();
    }
    return rust_wallet.exportUfvk();
  }

  Future<bool> hasSpendingKey() async {
    _checkBusy();
    if (useNewEngine) {
      return rust_engine.engineHasSpendingKey();
    }
    return rust_wallet.hasSpendingKey();
  }

  // -----------------------------------------------------------------------
  // Server
  // -----------------------------------------------------------------------

  Future<void> setServer(String url) async {
    _checkBusy();
    if (useNewEngine) {
      await rust_engine.engineSetServer(serverUrl: url);
      return;
    }
    await rust_wallet.setServer(serverUrl: url);
  }

  Future<String> getServerInfo() async {
    _checkBusy();
    return rust_wallet.getServerInfo();
  }

  // -----------------------------------------------------------------------
  // Prediction Markets (Polymarket only; Myriad HTTP removed 2026-05)
  // -----------------------------------------------------------------------

  /// Polymarket open positions for a Polygon `0x…` address (Data API via Rust engine).
  Future<List<Map<String, dynamic>>> getPolymarketPortfolio(
      String polygonAddress) async {
    try {
      final jsonStr = await rust_engine.enginePolymarketGetPositions(
          address: polygonAddress);
      final decoded = json.decode(jsonStr);
      if (decoded is! List) return [];
      return decoded.map<Map<String, dynamic>>((e) {
        final raw = e as Map<String, dynamic>;
        return <String, dynamic>{
          '_provider': 'polymarket',
          'market_title': raw['title'],
          'title': raw['title'],
          'outcome': raw['outcome'],
          'outcome_title': raw['outcome'],
          'shares': (raw['size'] as num?)?.toDouble() ?? 0.0,
          'current_price': (raw['curPrice'] as num?)?.toDouble() ?? 0.0,
          'cur_price': raw['curPrice'],
          'condition_id': raw['conditionId'],
          'conditionId': raw['conditionId'],
          'asset': raw['asset'],
          'negative_risk': raw['negativeRisk'],
          'negativeRisk': raw['negativeRisk'],
          'cash_pnl': raw['cashPnl'],
          'percent_pnl': raw['percentPnl'],
          'current_value': raw['currentValue'],
          'avg_price': raw['avgPrice'],
          'market_id': 0,
        };
      }).toList();
    } catch (e, st) {
      _log.e('[Polymarket] portfolio failed: $e\n$st');
      return [];
    }
  }

  // -------------------------------------------------------------------------
  // Polymarket — Gamma API (public, unauthenticated)
  // -------------------------------------------------------------------------

  static const _gammaApi = 'https://gamma-api.polymarket.com';

  static double _gammaF64(dynamic v) {
    if (v is num) return v.toDouble();
    return double.tryParse(v?.toString() ?? '') ?? 0;
  }

  /// Polymarket discovery rows (same grouping/quality as CLI `polymarket list`).
  ///
  /// Returns `PolymarketListRow`-shaped maps: `kind`, `title`, `market_count`,
  /// `volume_24hr`, `neg_risk`, `top_runners` (each runner: `label`, `price`,
  /// `volume_24hr`, `condition_id`).
  Future<List<Map<String, dynamic>>> polymarketDiscoveryRows({
    String? keyword,
    int limit = 20,
  }) async {
    try {
      final jsonStr = await rust_engine.enginePolymarketDiscover(
        keyword: keyword,
        limit: limit,
      );
      final decoded = json.decode(jsonStr) as Map<String, dynamic>;
      final rows = decoded['rows'];
      if (rows is! List) return [];
      _log.i(
          '[Polymarket] Discovery ${decoded['events_fetched']} events → ${rows.length} rows');
      return rows.map((e) => Map<String, dynamic>.from(e as Map)).toList();
    } catch (e, st) {
      _log.e('[Polymarket] discovery failed: $e\n$st');
      return [];
    }
  }

  /// Normalize a Polymarket market/event to unified format.
  Map<String, dynamic> _normalizePolymarket(Map<String, dynamic> m) {
    final conditionId = m['condition_id'] ?? m['conditionId'] ?? '';
    final question = m['question'] ?? m['title'] ?? '';
    final outcomePricesRaw = m['outcomePrices'] ?? m['outcome_prices'];
    final outcomePrices = outcomePricesRaw is String
        ? outcomePricesRaw
        : (outcomePricesRaw != null ? json.encode(outcomePricesRaw) : '[]');
    final outcomeLabelsRaw = m['outcomes'];
    final outcomeLabels = outcomeLabelsRaw is String
        ? outcomeLabelsRaw
        : (outcomeLabelsRaw != null
            ? json.encode(outcomeLabelsRaw)
            : '["Yes","No"]');
    final tokenIdsRaw = m['clobTokenIds'] ?? m['clob_token_ids'];
    final tokenIds = tokenIdsRaw is String
        ? tokenIdsRaw
        : (tokenIdsRaw != null ? json.encode(tokenIdsRaw) : '[]');
    final negRiskRaw = m['neg_risk'] ?? m['negRisk'];
    final negRisk =
        negRiskRaw is bool ? negRiskRaw : (negRiskRaw?.toString() == 'true');

    List<dynamic> prices = [];
    List<dynamic> labels = [];
    List<dynamic> tokens = [];
    try {
      prices = json.decode(outcomePrices) as List;
    } catch (_) {}
    try {
      labels = json.decode(outcomeLabels) as List;
    } catch (_) {}
    try {
      tokens = json.decode(tokenIds) as List;
    } catch (_) {}

    final outcomes = <Map<String, dynamic>>[];
    for (var i = 0; i < labels.length; i++) {
      outcomes.add({
        'title': labels[i]?.toString() ?? 'Outcome $i',
        'price': i < prices.length
            ? (double.tryParse(prices[i].toString()) ?? 0)
            : 0.0,
        'outcome_id': i,
        'token_id': i < tokens.length ? tokens[i].toString() : '',
      });
    }

    final volumeRaw = m['volume'];
    final volume = volumeRaw is num
        ? volumeRaw.toDouble()
        : (double.tryParse(volumeRaw?.toString() ?? '') ?? 0);
    final volume24 = _gammaF64(m['volume24hr'] ?? m['volume24Hr']);
    final acceptingOrders =
        m['acceptingOrders'] == true || m['accepting_orders'] == true;
    final bestBid = m['bestBid'] ?? m['best_bid'];
    final bestAsk = m['bestAsk'] ?? m['best_ask'];
    final spread = m['spread'];
    final groupTitle = m['groupItemTitle'] ?? m['group_item_title'];

    return {
      'id': conditionId,
      'conditionId': conditionId,
      'condition_id': conditionId,
      'title': question,
      'state': 'open',
      'outcomes': outcomes,
      'volume': volume,
      'volume24hr': volume24,
      'accepting_orders': acceptingOrders,
      'best_bid':
          bestBid is num ? bestBid : double.tryParse(bestBid?.toString() ?? ''),
      'best_ask':
          bestAsk is num ? bestAsk : double.tryParse(bestAsk?.toString() ?? ''),
      'spread':
          spread is num ? spread : double.tryParse(spread?.toString() ?? ''),
      'group_item_title': groupTitle?.toString(),
      'neg_risk': negRisk,
      '_provider': 'polymarket',
      '_condition_id': conditionId,
    };
  }

  /// Search Polymarket markets directly by text query.
  Future<List<Map<String, dynamic>>> searchPolymarketMarkets(
      String query) async {
    final uri = Uri.parse('$_gammaApi/markets').replace(queryParameters: {
      'active': 'true',
      'closed': 'false',
      'limit': '20',
      'order': 'volume24hr',
      'ascending': 'false',
      if (query.isNotEmpty) 'tag_slug': query,
    });
    _log.d('[Polymarket] GET $uri');
    final response = await http.get(uri);
    if (response.statusCode != 200) {
      _log.e(
          '[Polymarket] Markets API returned ${response.statusCode}: ${response.body.substring(0, response.body.length.clamp(0, 200))}');
      return [];
    }

    final body = json.decode(utf8.decode(response.bodyBytes));
    if (body is List) {
      final normalized = <Map<String, dynamic>>[];
      for (final e in body) {
        final mm = e as Map<String, dynamic>;
        if (await polymarketGammaMarketPassesQuality(mm)) {
          normalized.add(_normalizePolymarket(mm));
        }
      }
      _log.i(
          '[Polymarket] Markets returned ${normalized.length} results (quality-filtered)');
      return normalized;
    }
    return [];
  }

  /// Fetch a single Polymarket event by slug or ID.
  Future<Map<String, dynamic>?> getPolymarketEvent(String slug) async {
    final uri = Uri.parse('$_gammaApi/events/$slug');
    final response = await http.get(uri);
    if (response.statusCode != 200) return null;

    final body = json.decode(utf8.decode(response.bodyBytes));
    if (body is Map<String, dynamic>) return body;
    return null;
  }

  /// Fetch a single Polymarket market by condition_id (Gamma `condition_ids` query).
  Future<Map<String, dynamic>?> getPolymarketMarket(String conditionId) async {
    var hex = conditionId.trim();
    if (!hex.startsWith('0x')) hex = '0x$hex';
    final uri = Uri.parse('$_gammaApi/markets')
        .replace(queryParameters: {'condition_ids': hex});
    _log.d('[Polymarket] GET $uri');
    final response = await http.get(uri);
    if (response.statusCode != 200) {
      _log.e('[Polymarket] getPolymarketMarket HTTP ${response.statusCode}');
      return null;
    }

    final body = json.decode(utf8.decode(response.bodyBytes));
    if (body is! List || body.isEmpty) return null;
    final first = body.first;
    if (first is! Map<String, dynamic>) return null;
    return _normalizePolymarket(first);
  }
}
