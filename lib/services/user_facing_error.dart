import 'dart:async';
import 'dart:io';

import 'package:http/http.dart' as http;

import 'api_client.dart';
import 'app_log.dart';
import 'backend_transport.dart';

final _hasCuratedText = RegExp(r'[\u4e00-\u9fff\u3000-\u303f\uff00-\uffef]');

/// 诊断构建开关：`--dart-define=FQAPP_DEBUG_ERRORS=true` 时，把原始错误的
/// 类型 / 状态码 / 消息缀在文案后面，真机（尤其车机）上截个图就能定位；
/// 正式包编译时它是 false，用户看到的仍然只有干净文案。
const bool _debugErrors = bool.fromEnvironment('FQAPP_DEBUG_ERRORS');

String _tagged(String message, Object error) {
  if (!_debugErrors) return message;
  if (error is ApiException) {
    final upstream = error.upstreamCode ?? '-';
    final status = error.statusCode ?? '-';
    return '$message〔E$status/$upstream:${error.message}〕';
  }
  // Rust 侧的 panic 由 flutter_rust_bridge 包成 PanicException，它的 message
  // 就是「panicked at <file>:<line>: <原因>」——这一行才是定位关键。
  final detail = error.toString().replaceAll(RegExp(r'\s+'), ' ').trim();
  final short = detail.length > 220 ? '${detail.substring(0, 220)}…' : detail;
  return '$message〔$short〕';
}

/// The message a content page (search, ranks, author, comic, home, detail)
/// shows when a load fails. Raw exceptions can carry signed URLs or backend
/// response bodies — the rule playback_issue.dart states for the player holds
/// everywhere: they must never become the on-screen text. A plain English
/// `TimeoutException after 0:00:20…` in a Chinese UI is the symptom.
// Note: 错误文案映射的取舍(CJK 才透传)与审查批次记录 — 见
// .agents/notes/implemented/bug-fix/2026-09-19-cross-review-batch-fixes.md
String userFacingError(Object error) {
  if (error is ApiException) {
    // The client's own exceptions carry curated Chinese messages ('正文为空',
    // '搜索失败'); a bare upstream code like `NO_THIS_TONE` is not user text.
    final message = error.message.trim();
    if (message.isNotEmpty && _hasCuratedText.hasMatch(message)) return message;
    // Only this registration stage uses log.snssdk.com; other pool failures
    // (storage, invalid replies, key registration) need different diagnostics.
    if (message.startsWith('get device:')) {
      if (message.contains('device_register:') &&
          message.contains('Network(')) {
        return '设备注册连接失败，请检查 log.snssdk.com:443 的网络与拦截规则后重试，无需关闭代理';
      }
      return '设备初始化失败，请稍后重试';
    }
    // 原始原因必须留在日志里：这里统一换成「加载失败，请稍后重试」之后，
    // 界面上就再也看不出是哪个接口、什么错误码了（车机排障时尤其要命）。
    // 只记类型与消息，不记 URL / query / 请求体。
    AppLog.w(
      'ui-error',
      '未映射的 ApiException: status=${error.statusCode ?? '-'} '
          'code=${error.upstreamCode ?? '-'} '
          'message=${message.isEmpty ? '(空)' : message}',
    );
    return _tagged('加载失败，请稍后重试', error);
  }
  if (error is TimeoutException) return '加载超时，请检查网络后重试';
  // The core's own deadline arrives as an abort, not a TimeoutException.
  if (error is BackendRequestAborted && error.timedOut) {
    return '加载超时，请检查网络后重试';
  }
  if (error is SocketException || error is http.ClientException) {
    // API calls go through the local backend, so a refused loopback
    // connection says nothing about the device's actual connectivity.
    return '网络连接异常，请稍后重试';
  }
  if (error is FormatException) return '内容解析失败，请稍后重试';
  AppLog.w('ui-error', '未映射的错误类型: ${error.runtimeType} $error');
  return _tagged('加载失败，请稍后重试', error);
}
