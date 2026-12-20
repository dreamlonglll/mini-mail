#!/usr/bin/env python3
"""e2e 辅助：往假邮件服务商投递测试邮件、查看某个文件夹的邮件与标记。只连本机 fake-mail-provider。

用法：
  mailbox.py send --to alice@example.test --subject "主题" [--body "正文"] [--from tester@example.test]
  mailbox.py list --user alice@example.test --password alice-e2e-pass [--folder INBOX] [--subject 关键词]
      输出 JSON 数组：[{"uid":..,"subject":..,"flags":[..]}]

默认连接 127.0.0.1:1143（IMAP）与 127.0.0.1:1025（SMTP），可用 --imap / --smtp 改。
"""
import argparse
import email
import email.header
import imaplib
import json
import smtplib
import sys
import time
from email.message import EmailMessage
from email.utils import format_datetime, make_msgid
from datetime import datetime, timezone


def decode(value):
    if value is None:
        return ""
    parts = []
    for text, charset in email.header.decode_header(value):
        if isinstance(text, bytes):
            parts.append(text.decode(charset or "utf-8", errors="replace"))
        else:
            parts.append(text)
    return "".join(parts)


def cmd_send(args):
    host, port = args.smtp.split(":")
    msg = EmailMessage()
    msg["From"] = args.sender
    msg["To"] = args.to
    msg["Subject"] = args.subject
    msg["Date"] = format_datetime(datetime.now(timezone.utc))
    msg["Message-ID"] = make_msgid(domain="e2e.example.test")
    msg.set_content(args.body or f"e2e 测试邮件：{args.subject}\n发送时间 {time.strftime('%H:%M:%S')}")
    with smtplib.SMTP(host, int(port), timeout=15) as smtp:
        smtp.send_message(msg)
    print(json.dumps({"sent": True, "message_id": msg["Message-ID"]}, ensure_ascii=False))


def cmd_list(args):
    host, port = args.imap.split(":")
    imap = imaplib.IMAP4(host, int(port))
    try:
        imap.login(args.user, args.password)
        typ, _ = imap.select(f'"{args.folder}"', readonly=True)
        if typ != "OK":
            print(json.dumps({"error": f"无法打开文件夹 {args.folder}"}, ensure_ascii=False))
            sys.exit(1)
        typ, data = imap.uid("SEARCH", None, "ALL")
        uids = data[0].split() if data and data[0] else []
        result = []
        for uid in uids:
            typ, fetched = imap.uid("FETCH", uid, "(FLAGS BODY.PEEK[HEADER.FIELDS (SUBJECT)])")
            flags = []
            subject = ""
            for item in fetched:
                if isinstance(item, tuple):
                    meta = item[0].decode(errors="replace")
                    if "FLAGS (" in meta:
                        flags = meta.split("FLAGS (", 1)[1].split(")", 1)[0].split()
                    subject = decode(email.message_from_bytes(item[1]).get("Subject"))
            if args.subject and args.subject not in subject:
                continue
            result.append({"uid": int(uid), "subject": subject, "flags": flags})
        print(json.dumps(result, ensure_ascii=False))
    finally:
        try:
            imap.logout()
        except Exception:
            pass


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--imap", default="127.0.0.1:1143")
    parser.add_argument("--smtp", default="127.0.0.1:1025")
    sub = parser.add_subparsers(dest="cmd", required=True)
    send = sub.add_parser("send")
    send.add_argument("--to", required=True)
    send.add_argument("--subject", required=True)
    send.add_argument("--body")
    send.add_argument("--from", dest="sender", default="tester@external.example.test")
    lst = sub.add_parser("list")
    lst.add_argument("--user", required=True)
    lst.add_argument("--password", required=True)
    lst.add_argument("--folder", default="INBOX")
    lst.add_argument("--subject")
    args = parser.parse_args()
    {"send": cmd_send, "list": cmd_list}[args.cmd](args)


if __name__ == "__main__":
    main()
