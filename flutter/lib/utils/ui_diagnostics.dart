// UI diagnostics of a window's isolate, written to the RustDesk log (`main_display_windows_log`, level `info`).
//
// Continuous lines:
// - `[ui-error]`: every `FlutterError.onError` report (build, layout, paint, gestures) and every uncaught error of
//   `PlatformDispatcher.onError`, with the first `_kStackLines` stack lines. A message identical to the previous one
//   is logged at most once per `_kRepeatInterval`; the line carries the count of repeats it stands for.
// - `[ui-pointer]`: pointer-down events reaching `GestureBinding.pointerRouter`, at most one line per
//   `_kPointerInterval`, with the count since the last line and the hit-test path at the event position
//   (`RendererBinding.hitTestInView`), the blockers on it (`RenderAbsorbPointer`, `RenderIgnorePointer`, modal
//   barriers) and the primary focus.
// - `[ui-stall]`: the isolate's event loop ran late by `_kLagWarn` or more (drift of a 1 s `Timer.periodic`), a
//   `main_ui_ping` round trip through the `flutter_rust_bridge` worker pool took `_kPingWarn` or more, or
//   `dead-clicks`: `_kDeadClicks` pointer-downs within `_kDeadClickWindow` whose hit-test path holds no
//   `RenderPointerListener` (the render object of every `Listener` / `GestureDetector`), holds an input blocker or a
//   `RenderBox` without a size, or whose hit test threw.
// - `[ui-slow-frame]`: a frame whose build or raster duration reached `_kSlowFrame`.
// - `[ui-lifecycle]` / `[ui-metrics]`: `AppLifecycleState` changes and view size / pixel ratio changes.
// - `[ui-alive]`: every `_kAliveInterval`, frames, pointer-downs, errors, max event-loop lag and max ping since the
//   previous line.
//
// State dump `[ui-dump]` (several lines, one `reason`): views, lifecycle, focus, routes and dialogs, input blockers,
// render boxes without a size, hit-test paths at each view center and at the last pointer-down, counters. Written on:
// - a change of `main_diag_request_stamp()` (the external watcher or the user touches `diag-request` in the config
//   directory), polled every `_kDiagPoll`;
// - the first occurrence of a new `[ui-error]` message (at most once per `_kAutoDumpInterval`);
// - the end of a `[ui-stall]`.
//
// The Rust side (`src/ui_watchdog.rs`) receives the isolate's heartbeat every second (`main_ui_heartbeat`) and logs a
// window whose heartbeat stops.

import 'dart:async';
import 'dart:ui';

import 'package:flutter/foundation.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/scheduler.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/state_model.dart';

const int _kStackLines = 12;
const int _kPathLines = 24;
const Duration _kRepeatInterval = Duration(seconds: 60);
const Duration _kPointerInterval = Duration(seconds: 2);
const Duration _kAliveInterval = Duration(minutes: 5);
const Duration _kLagWarn = Duration(seconds: 2);
const Duration _kPingWarn = Duration(seconds: 2);
const Duration _kPingInterval = Duration(seconds: 5);
const Duration _kSlowFrame = Duration(milliseconds: 500);
const Duration _kDiagPoll = Duration(seconds: 2);
const Duration _kAutoDumpInterval = Duration(minutes: 5);
const int _kDeadClicks = 5;
const Duration _kDeadClickWindow = Duration(seconds: 30);

/// Times of the dead pointer-downs within `_kDeadClickWindow`.
final List<DateTime> _deadClicks = [];
DateTime _lastFrameAt = DateTime.fromMillisecondsSinceEpoch(0);

bool _isDeadPath(List<String> path) =>
    path.isEmpty ||
    path.first.startsWith('hit-test threw') ||
    !path.any((p) => p.startsWith('RenderPointerListener')) ||
    path.any((p) =>
        p.contains('NO SIZE') ||
        p.contains('AbsorbPointer(absorbing=true') ||
        p.contains('IgnorePointer(ignoring=true'));

void _checkDeadClick(DateTime at, Offset position, int viewId, List<String> path) {
  if (!_isDeadPath(path)) {
    _deadClicks.clear();
    return;
  }
  _deadClicks.add(at);
  _deadClicks.removeWhere((t) => at.difference(t) > _kDeadClickWindow);
  if (_deadClicks.length >= _kDeadClicks) {
    _log('[ui-stall] dead-clicks count=${_deadClicks.length} window_s=${_kDeadClickWindow.inSeconds}'
        ' lastFrameAgoMs=${DateTime.now().difference(_lastFrameAt).inMilliseconds}'
        ' view=$viewId at=${position.dx.toStringAsFixed(0)},${position.dy.toStringAsFixed(0)} ${_summarizePath(path)}');
    _deadClicks.clear();
    _lastAutoDump = DateTime.fromMillisecondsSinceEpoch(0);
    _autoDump('dead-clicks');
  }
}

bool _installed = false;
String _lastError = '';
DateTime _lastErrorAt = DateTime.fromMillisecondsSinceEpoch(0);
int _errorRepeats = 0;
int _errors = 0;
int _frames = 0;
int _pointerDowns = 0;
int _pointerDownsLogged = 0;
DateTime _lastPointerAt = DateTime.fromMillisecondsSinceEpoch(0);
Offset? _lastPointerPosition;
int _lastPointerViewId = 0;
int _maxLagMs = 0;
int _maxPingMs = 0;
DateTime _lastAutoDump = DateTime.fromMillisecondsSinceEpoch(0);
final Set<String> _seenErrors = {};

void _log(String message) {
  try {
    bind.mainDisplayWindowsLog(message: '$message window=${stateGlobal.windowId}');
  } catch (_) {}
}

String _clip(String s, int n) => s.length > n ? '${s.substring(0, n)}…' : s;

void _logError(String source, Object error, StackTrace? stack) {
  _errors++;
  final text = '$source: $error';
  final now = DateTime.now();
  if (text == _lastError && now.difference(_lastErrorAt) < _kRepeatInterval) {
    _errorRepeats++;
    return;
  }
  final repeats = text == _lastError ? _errorRepeats : 0;
  _lastError = text;
  _lastErrorAt = now;
  _errorRepeats = 0;
  final lines = (stack?.toString() ?? '')
      .split('\n')
      .where((l) => l.trim().isNotEmpty)
      .take(_kStackLines)
      .join(' <- ');
  _log('[ui-error] ${_clip(text, 600)} | repeats=$repeats | $lines');
  if (_seenErrors.add(_clip(text, 200))) {
    _autoDump('new-error');
  }
}

void _autoDump(String reason) {
  final now = DateTime.now();
  if (now.difference(_lastAutoDump) < _kAutoDumpInterval) return;
  _lastAutoDump = now;
  // After the current frame, so that the dump reads a laid-out tree.
  SchedulerBinding.instance.addPostFrameCallback((_) => dumpUiState(reason));
  SchedulerBinding.instance.scheduleFrame();
  Timer(const Duration(seconds: 2), () {
    if (_lastDumpAt.isBefore(now)) dumpUiState('$reason (no frame)');
  });
}

String _describeTarget(HitTestTarget t) {
  if (t is RenderAbsorbPointer) return 'RenderAbsorbPointer(absorbing=${t.absorbing})';
  if (t is RenderIgnorePointer) return 'RenderIgnorePointer(ignoring=${t.ignoring})';
  if (t is RenderBox) {
    return '${t.runtimeType}${t.hasSize ? '' : '(NO SIZE)'}';
  }
  return t.runtimeType.toString();
}

List<String> _hitPath(Offset position, int viewId) {
  try {
    final result = HitTestResult();
    RendererBinding.instance.hitTestInView(result, position, viewId);
    return result.path.map((e) => _describeTarget(e.target)).toList();
  } catch (e) {
    return ['hit-test threw: ${_clip('$e', 300)}'];
  }
}

String _summarizePath(List<String> path) {
  final blockers = path
      .where((p) =>
          p.contains('AbsorbPointer(absorbing=true') ||
          p.contains('IgnorePointer(ignoring=true') ||
          p.contains('ModalBarrier') ||
          p.contains('NO SIZE'))
      .toList();
  final shown = path.length > _kPathLines
      ? [...path.take(_kPathLines ~/ 2), '…', ...path.skip(path.length - _kPathLines ~/ 2)]
      : path;
  return 'len=${path.length} blockers=[${blockers.join(', ')}] path=${shown.join(' > ')}';
}

String _focus() {
  final f = FocusManager.instance.primaryFocus;
  if (f == null) return 'none';
  return '${f.debugLabel ?? f.runtimeType} ctx=${f.context?.widget.runtimeType}';
}

DateTime _lastDumpAt = DateTime.fromMillisecondsSinceEpoch(0);

/// Writes the `[ui-dump]` lines of this isolate (see the file comment).
void dumpUiState(String reason) {
  _lastDumpAt = DateTime.now();
  final p = '[ui-dump] reason=$reason';
  try {
    for (final v in PlatformDispatcher.instance.views) {
      _log('$p view=${v.viewId} physical=${v.physicalSize.width.toStringAsFixed(0)}x'
          '${v.physicalSize.height.toStringAsFixed(0)} dpr=${v.devicePixelRatio}');
    }
    _log('$p lifecycle=${SchedulerBinding.instance.lifecycleState} phase=${SchedulerBinding.instance.schedulerPhase}'
        ' hasScheduledFrame=${SchedulerBinding.instance.hasScheduledFrame}'
        ' framesEnabled=${SchedulerBinding.instance.framesEnabled} focus=${_focus()}');
    _log('$p counters frames=$_frames downs=$_pointerDowns errors=$_errors maxLagMs=$_maxLagMs'
        ' maxPingMs=$_maxPingMs lastError=${_clip(_lastError, 300)}');
    // Element tree: routes, dialogs, overlays and input blockers.
    final interesting = <String>[];
    var elements = 0;
    void visit(Element e, int depth) {
      elements++;
      final w = e.widget;
      final type = w.runtimeType.toString();
      if (w is AbsorbPointer && w.absorbing) interesting.add('d$depth AbsorbPointer(absorbing)');
      if (w is IgnorePointer && w.ignoring) interesting.add('d$depth IgnorePointer(ignoring)');
      if (w is Offstage && w.offstage) interesting.add('d$depth Offstage(offstage)');
      if (w is ModalBarrier) interesting.add('d$depth ModalBarrier(dismissible=${w.dismissible})');
      if (type.startsWith('_ModalScope') || w is Dialog || w is AlertDialog || type.contains('Dialog')) {
        final route = ModalRoute.of(e);
        interesting.add('d$depth $type route=${route?.settings.name ?? route?.runtimeType}'
            ' current=${route?.isCurrent} active=${route?.isActive}');
      }
      if (w is Overlay) interesting.add('d$depth Overlay');
      e.visitChildren((c) => visit(c, depth + 1));
    }

    final root = WidgetsBinding.instance.rootElement;
    if (root != null) visit(root, 0);
    _log('$p elements=$elements interesting=${interesting.length}');
    for (var i = 0; i < interesting.length; i += 20) {
      _log('$p tree ${interesting.skip(i).take(20).join(' | ')}');
    }
    // Render tree: boxes without a size, which hit testing cannot enter.
    for (final rv in RendererBinding.instance.renderViews) {
      var boxes = 0;
      final noSize = <String>[];
      void visitRender(RenderObject r, int depth) {
        if (r is RenderBox) {
          boxes++;
          if (!r.hasSize && noSize.length < 15) noSize.add('d$depth ${r.runtimeType}');
        }
        r.visitChildren((c) => visitRender(c, depth + 1));
      }

      visitRender(rv, 0);
      final view = rv.flutterView;
      final size = '${rv.size.width.toStringAsFixed(0)}x${rv.size.height.toStringAsFixed(0)}';
      _log('$p render view=${view.viewId} size=$size boxes=$boxes noSize=[${noSize.join(', ')}]');
      final center = Offset(view.physicalSize.width / view.devicePixelRatio / 2,
          view.physicalSize.height / view.devicePixelRatio / 2);
      _log('$p hit center view=${view.viewId} ${_summarizePath(_hitPath(center, view.viewId))}');
    }
    final last = _lastPointerPosition;
    if (last != null) {
      _log('$p hit last-pointer view=$_lastPointerViewId at=${last.dx.toStringAsFixed(0)},'
          '${last.dy.toStringAsFixed(0)} ${_summarizePath(_hitPath(last, _lastPointerViewId))}');
    }
  } catch (e, st) {
    _log('$p threw ${_clip('$e', 300)} ${st.toString().split('\n').take(6).join(' <- ')}');
  }
}

class _Observer with WidgetsBindingObserver {
  String _metrics = '';

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    _log('[ui-lifecycle] $state');
  }

  @override
  void didChangeMetrics() {
    final m = PlatformDispatcher.instance.views
        .map((v) => 'v${v.viewId}:${v.physicalSize.width.toStringAsFixed(0)}x'
            '${v.physicalSize.height.toStringAsFixed(0)}@${v.devicePixelRatio}')
        .join(' ');
    if (m == _metrics) return;
    _metrics = m;
    _log('[ui-metrics] $m');
  }
}

/// Installs the hooks of the file comment once per isolate. MUST run after `platformFFI.init()`, since `_log()` calls
/// into the native library.
void installUiDiagnostics() {
  if (_installed) return;
  _installed = true;
  final previousFlutterError = FlutterError.onError;
  FlutterError.onError = (details) {
    _logError('${details.library ?? 'flutter'} ${details.context?.toDescription() ?? ''}'.trim(),
        details.exception, details.stack);
    previousFlutterError?.call(details);
  };
  final previousPlatformError = PlatformDispatcher.instance.onError;
  PlatformDispatcher.instance.onError = (error, stack) {
    _logError('uncaught', error, stack);
    return previousPlatformError?.call(error, stack) ?? false;
  };
  GestureBinding.instance.pointerRouter.addGlobalRoute((event) {
    if (event is! PointerDownEvent) return;
    _pointerDowns++;
    _lastPointerPosition = event.position;
    _lastPointerViewId = event.viewId;
    final now = DateTime.now();
    final path = _hitPath(event.position, event.viewId);
    _checkDeadClick(now, event.position, event.viewId, path);
    if (now.difference(_lastPointerAt) < _kPointerInterval) return;
    _lastPointerAt = now;
    _log('[ui-pointer] down view=${event.viewId} at=${event.position.dx.toStringAsFixed(0)},'
        '${event.position.dy.toStringAsFixed(0)} downs=${_pointerDowns - _pointerDownsLogged}'
        ' dead=${_isDeadPath(path)} focus=${_focus()} ${_summarizePath(path)}');
    _pointerDownsLogged = _pointerDowns;
  });
  SchedulerBinding.instance.addTimingsCallback((timings) {
    _frames += timings.length;
    _lastFrameAt = DateTime.now();
    for (final t in timings) {
      if (t.buildDuration >= _kSlowFrame || t.rasterDuration >= _kSlowFrame) {
        _log('[ui-slow-frame] build=${t.buildDuration.inMilliseconds}ms raster=${t.rasterDuration.inMilliseconds}ms'
            ' total=${t.totalSpan.inMilliseconds}ms');
      }
    }
  });
  WidgetsBinding.instance.addObserver(_Observer());

  // Event-loop lag and the Rust heartbeat.
  var expected = DateTime.now().add(const Duration(seconds: 1));
  var stalled = false;
  Timer.periodic(const Duration(seconds: 1), (_) {
    final now = DateTime.now();
    final lag = now.difference(expected);
    expected = now.add(const Duration(seconds: 1));
    final lagMs = lag.inMilliseconds < 0 ? 0 : lag.inMilliseconds;
    if (lagMs > _maxLagMs) _maxLagMs = lagMs;
    try {
      bind.mainUiHeartbeat(
          windowId: stateGlobal.windowId, lagMs: lagMs, pointerDowns: _pointerDowns, frames: _frames);
    } catch (_) {}
    if (lag >= _kLagWarn) {
      stalled = true;
      _log('[ui-stall] event-loop lag_ms=$lagMs');
    } else if (stalled) {
      stalled = false;
      _autoDump('after-stall');
    }
  });

  // Round trip through the flutter_rust_bridge worker pool.
  var pingInFlight = false;
  Timer.periodic(_kPingInterval, (_) async {
    if (pingInFlight) {
      _log('[ui-stall] ping still in flight after ${_kPingInterval.inSeconds}s');
      return;
    }
    pingInFlight = true;
    final sent = DateTime.now();
    try {
      await bind.mainUiPing(sentMs: sent.millisecondsSinceEpoch);
    } catch (_) {}
    pingInFlight = false;
    final ms = DateTime.now().difference(sent).inMilliseconds;
    if (ms > _maxPingMs) _maxPingMs = ms;
    if (ms >= _kPingWarn.inMilliseconds) _log('[ui-stall] ping_ms=$ms');
  });

  // On-demand dump.
  var stamp = 0;
  try {
    stamp = bind.mainDiagRequestStamp();
  } catch (_) {}
  Timer.periodic(_kDiagPoll, (_) {
    var s = stamp;
    try {
      s = bind.mainDiagRequestStamp();
    } catch (_) {}
    if (s != stamp) {
      stamp = s;
      dumpUiState('diag-request');
    }
  });

  var frames = 0, downs = 0, errors = 0;
  Timer.periodic(_kAliveInterval, (_) {
    _log('[ui-alive] frames=${_frames - frames} downs=${_pointerDowns - downs} errors=${_errors - errors}'
        ' maxLagMs=$_maxLagMs maxPingMs=$_maxPingMs lastError=${_clip(_lastError, 160)}');
    frames = _frames;
    downs = _pointerDowns;
    errors = _errors;
    _maxLagMs = 0;
    _maxPingMs = 0;
  });
}
