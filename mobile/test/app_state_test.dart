// AppState：重读账户列表期间收到的事件不能丢。

import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/state/app_state.dart';

import 'support/fake_repository.dart';

const _failed = AccountStatus(kind: SyncStateKind.error, detail: '连不上邮件服务器');
const _online = AccountStatus(kind: SyncStateKind.listening);

/// 读收件箱时停住，直到测试放行：模拟重读到一半时来了事件
class _SlowRepository extends FakeRepository {
  _SlowRepository({super.accounts, super.servers, super.folders});

  Completer<void>? gate;

  @override
  Future<List<FolderInfo>> listFolders(int accountId) async {
    final result = await super.listFolders(accountId);
    await gate?.future;
    return result;
  }
}

FolderInfo _inbox(int unread) =>
    makeFolder(10, 1, '收件箱', role: FolderRoleKind.inbox, unread: unread);

_SlowRepository _repo() => _SlowRepository(
  accounts: [makeAccount(1, 'me@gmail.com', status: _failed, serverId: 7)],
  servers: [makeServer(7, '家里的服务器')],
  folders: {
    1: [_inbox(3)],
  },
);

/// 仓库里的状态和事件一起变，与 Rust 侧一致
void _goOnline(_SlowRepository repo) {
  repo.accounts[0] = makeAccount(
    1,
    'me@gmail.com',
    status: _online,
    serverId: 7,
  );
  repo.emit(
    makeEvent(MailEventKind.accountState, accountId: 1, status: _online),
  );
}

void main() {
  test('启动时读到一半账户连上了：不会一直停在连不上', () async {
    final repo = _repo()..gate = Completer();
    final state = AppState(repo);
    addTearDown(state.dispose);
    final started = state.start();
    await pumpEventQueue();
    expect(state.loaded, isFalse);

    _goOnline(repo);
    await pumpEventQueue();
    repo.gate!.complete();
    await started;
    expect(state.accountById(1)!.status, _online);
    // 服务器的状态汇总也要跟着重读，不能停在读到一半时的结果
    await Future<void>.delayed(const Duration(milliseconds: 600));
    expect(state.serverById(7)!.health, ServerHealthKind.connected);
  });

  test('重读期间状态变了：以事件为准，不被读到的旧列表盖掉', () async {
    final repo = _repo();
    final state = AppState(repo);
    addTearDown(state.dispose);
    await state.start();
    expect(state.accountById(1)!.status, _failed);

    repo.gate = Completer();
    final reloading = state.reloadAccounts();
    await pumpEventQueue();
    _goOnline(repo);
    await pumpEventQueue();
    repo.gate!.complete();
    await reloading;
    expect(state.accountById(1)!.status, _online);
  });

  test('重读期间收到新邮件：未读数读完后补读一次', () async {
    final repo = _repo()..gate = Completer();
    final state = AppState(repo);
    addTearDown(state.dispose);
    final started = state.start();
    await pumpEventQueue();

    repo.folders[1] = [_inbox(4)];
    repo.emit(makeEvent(MailEventKind.foldersUpdated, accountId: 1));
    // 事件触发的重读先跑完，再放行启动时那次读取（它手里是旧的未读数）
    final slow = repo.gate!;
    repo.gate = null;
    await Future<void>.delayed(const Duration(milliseconds: 300));
    slow.complete();
    await started;
    await Future<void>.delayed(const Duration(milliseconds: 300));
    expect(state.inboxOf(1)!.unread, 4);
  });
}
