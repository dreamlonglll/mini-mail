// 写信用到的纯函数：收件人输入框的切分与补全（与桌面端 matching_contacts 一致）、签名段的替换。

import 'package:flutter_test/flutter_test.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/state/compose_models.dart';

const _contacts = [
  AddressInfo(name: '韩梅梅', email: 'hanmeimei@163.com'),
  AddressInfo(email: 'lilei@qq.com'),
  AddressInfo(name: 'Zhang, San', email: 'zs@example.com'),
  AddressInfo(name: '王 "小" 明', email: 'wxm@example.com'),
];

void main() {
  test('正在输入的一段：最后一个不在引号里的中英文逗号、分号之后', () {
    expect(currentTokenStart('han'), 0);
    expect(currentTokenStart('a@b.com, han'), 8);
    expect(currentTokenStart('a@b.com；han'), 8);
    expect(currentTokenStart('"Zhang, San" <zs@example.com>'), 0);
  });

  test('已经填了的地址：取尖括号里的邮箱，没有尖括号时取整段，统一小写', () {
    expect(
      enteredEmails(
        '韩梅梅 <HanMeiMei@163.com>, lilei@qq.com；"Zhang, San" <zs@example.com>',
      ),
      {'hanmeimei@163.com', 'lilei@qq.com', 'zs@example.com'},
    );
    expect(enteredEmails(' , ;'), isEmpty);
  });

  test('补全候选：按名字或邮箱匹配（不分大小写），已经填了的不列，空白不匹配', () {
    expect(matchContacts('', _contacts), isEmpty);
    expect(matchContacts('a@b.com, ', _contacts), isEmpty);
    expect(matchContacts('HAN', _contacts).map((c) => c.email), [
      'hanmeimei@163.com',
      'zs@example.com',
    ], reason: '邮箱或名字（Zhang）包含就算');
    expect(matchContacts('梅', _contacts).map((c) => c.email), [
      'hanmeimei@163.com',
    ]);
    expect(
      matchContacts('hanmeimei@163.com, li', _contacts).map((c) => c.email),
      ['lilei@qq.com'],
    );
    expect(
      matchContacts('hanmeimei@163.com, hanm', _contacts),
      isEmpty,
      reason: '已经填了的不再列出',
    );
    expect(matchContacts('example', _contacts).map((c) => c.email), [
      'zs@example.com',
      'wxm@example.com',
    ]);
  });

  test('补全候选最多 6 个', () {
    final many = [
      for (var i = 0; i < 10; i++) AddressInfo(email: 'user$i@example.com'),
    ];
    expect(matchContacts('user', many), hasLength(kMaxContactSuggestions));
  });

  test('选中候选：只替换正在输入的一段，名字里有分隔符时加引号，后面接「, 」', () {
    expect(completeRecipient('han', _contacts[0]), '韩梅梅 <hanmeimei@163.com>, ');
    expect(
      completeRecipient('韩梅梅 <hanmeimei@163.com>,li', _contacts[1]),
      '韩梅梅 <hanmeimei@163.com>, lilei@qq.com, ',
    );
    expect(
      completeRecipient('zh', _contacts[2]),
      '"Zhang, San" <zs@example.com>, ',
    );
    expect(
      completeRecipient('wang', _contacts[3]),
      '王 小 明 <wxm@example.com>, ',
      reason: '名字里的引号去掉',
    );
  });

  test('签名段：空一行后是签名；没有签名时为空', () {
    expect(signatureBlockOf('  李雷\n手机：123  '), '\n\n李雷\n手机：123');
    expect(signatureBlockOf('   '), '');
  });

  test('换发件账户：正文里原账户的签名段换成新账户的；找不到原签名段时不动', () {
    const body = '你好\n\n李雷\n> 引用';
    expect(
      replaceSignatureBlock(body, '\n\n李雷', '\n\nLi Lei'),
      '你好\n\nLi Lei\n> 引用',
    );
    expect(replaceSignatureBlock(body, '\n\n李雷', ''), '你好\n> 引用');
    expect(replaceSignatureBlock(body, '\n\n韩梅梅', '\n\nLi Lei'), isNull);
    expect(replaceSignatureBlock(body, '', '\n\nLi Lei'), isNull);
  });
}
