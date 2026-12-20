// 邮件列表的分页：本地先翻页，翻完再从服务器回填；收到本文件夹的事件时重读。

import 'package:flutter_test/flutter_test.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/state/message_list_controller.dart';

import 'support/fake_repository.dart';

void main() {
  FakeRepository repoWith(int count) => FakeRepository(
    messages: {
      10: [for (var i = 0; i < count; i++) makeMessage(i + 1, 10, '第 $i 封')],
    },
  );

  test('本地翻完后从服务器回填，OlderLoaded 后读出新增的邮件', () async {
    final repo = repoWith(3);
    final controller = MessageListController(
      repo: repo,
      accountId: 1,
      folderId: 10,
      events: repo.events(),
      pageSize: 2,
    );
    await controller.start();
    expect(controller.items, hasLength(2));
    expect(repo.calls, contains('syncFolder(10)'));

    await controller.loadMore();
    expect(controller.items, hasLength(3), reason: '本地还有一封');
    expect(repo.calls, isNot(contains('loadOlder(10)')));

    await controller.loadMore();
    expect(repo.calls, contains('loadOlder(10)'), reason: '本地翻完了才回填');
    expect(controller.loadingOlder, isTrue);

    repo.messages[10]!.add(makeMessage(99, 10, '更早的一封'));
    repo.emit(
      makeEvent(
        MailEventKind.olderLoaded,
        accountId: 1,
        folderId: 10,
        added: 1,
        hasMore: false,
      ),
    );
    await pumpEventQueue();
    expect(controller.loadingOlder, isFalse);
    expect(controller.items, hasLength(4));
    expect(controller.canLoadMore, isFalse);
    controller.dispose();
  });

  test('下拉刷新等到本文件夹更新就结束', () async {
    final repo = repoWith(1);
    final controller = MessageListController(
      repo: repo,
      accountId: 1,
      folderId: 10,
      events: repo.events(),
    );
    await controller.start();
    final refreshing = controller.refresh();
    await pumpEventQueue();
    expect(repo.calls, contains('syncNow(1)'));
    repo.messages[10]!.insert(0, makeMessage(50, 10, '新邮件'));
    repo.emit(
      makeEvent(MailEventKind.messagesUpdated, accountId: 1, folderId: 10),
    );
    await refreshing;
    expect(controller.items.first.subject, '新邮件');
    controller.dispose();
  });
}
