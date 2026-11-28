part of 'player_page.dart';

/// 播放页的「提前准备下一集」：边看边缓存、快播完时预热下一集的播放器、
/// 起播失败后的静默重试与取流。
///
/// 从 `player_page.dart` 挪进 part 文件，避免主文件继续超过行数预算；
/// 同库扩展仍是 `_PlayerPageState` 的方法。
extension _PlayerPagePreload on _PlayerPageState {
  /// 边看边往后缓存：这一集出画面后，把后面几集排进离线下载队列，
  /// 断网 / 信号差的时候也能接着看。
  ///
  /// 与小说阅读时预取前后各一章同构，区别是短剧一集几十 MB，所以默认
  /// 限 Wi-Fi、限 5 集，并且只保留最近的一段（见 [_trimAutoCache]）。
  /// 用户手动下载的一律不碰：那批记录的 `auto` 是 false。
  void _scheduleAutoCache(NativePlayer player) {
    if (!widget.shortSeries || widget.bookId.isEmpty) return;
    if (_autoCacheFor == _index) return;
    // 同一集的首帧会来好几次（起播、换流、重试），别每次都把等待推后。
    if (_autoCacheTimer != null && _autoCacheTimerIndex == _index) return;
    _autoCacheTimer?.cancel();
    _autoCacheTimerIndex = _index;
    // 起播后很快就排下一集：原来等 2 秒，连播时下一集常常还没排上就切走了，
    // 「提前备好一集」等于没生效。这里降到 800ms，只够让本集先稳住带宽。
    _autoCacheTimer = Timer(const Duration(milliseconds: 800), () {
      _autoCacheTimer = null;
      _autoCacheTimerIndex = null;
      // 判活用播放器实例而不是 generation：换流重试会让 generation 递增，
      // 拿旧的 generation 判会把这一集的预缓存白白放弃掉。
      if (!mounted || !identical(player, _player)) return;
      if (_autoCacheFor == _index) return;
      unawaited(_autoCacheNext());
    });
  }

  /// 当前实际在播的画质（短边），取不到返回 null。
  ///
  /// 优先用选档时记下的质量：`variants` 里可能有两条 url 相同、质量不同的
  /// 别名流，按 url 反查只会拿到第一条，不一定是正在播的那条。没选过档时看
  /// 播放器解码尺寸的短边——播的是上游默认流时，它到底绑到哪一档客户端并不
  /// 知道，但解码后就有答案了。两者都取不到才退回按 url 认领。
  int? _playingQualityHeight() {
    final selected = _renditionQualityHeight;
    if (selected != null) return selected;
    final width = _player?.videoWidth ?? 0;
    final height = _player?.videoHeight ?? 0;
    if (width > 0 && height > 0) {
      return width < height ? width : height;
    }
    final source = _currentSource;
    if (source == null) return null;
    for (final variant in source.variants) {
      if (variant.url != source.url) continue;
      return variant.qualityHeight > 0 ? variant.qualityHeight : null;
    }
    return null;
  }

  Future<void> _autoCacheNext() async {
    if (!hasCompleteEpisodeCatalogue(widget.eps)) return;
    final index = _index;
    final prefs = DramaCachePreferences.instance;
    final ahead = prefs.ahead.value;
    if (ahead <= 0) return;
    final upcoming = autoCacheEpisodes(
      episodes: widget.eps,
      currentIndex: index,
      ahead: ahead,
    );
    if (upcoming.isEmpty) return;
    // store 未就绪（Hive 未初始化的测试环境）直接跳过，别碰 openBox。
    if (!_downloadStore.isReady) return;
    if (prefs.wifiOnly.value) {
      // 测不出网络形态时按「不是 Wi-Fi」处理：自动缓存没有流量确认兜底。
      final view = await probeConnectivity();
      if (view == null || !view.online || view.metered) return;
    }
    if (!mounted) return;
    try {
      await _downloader.enqueue(
        drama: CachedDrama(
          id: widget.bookId,
          title: _seriesTitle,
          cover: widget.cover,
          episodes: widget.eps,
        ),
        episodes: upcoming,
        auto: true,
        // 用户在面板里挑过画质就守那个上限；没挑过就跟**当前正在播的这一档**
        // 保持一致 —— 播放器已经按网速/清晰度选过一次了，自动缓存再自作
        // 主张挑最高档，只会让流量和空间白涨。
        maxHeight: prefs.downloadHeight.value != 0
            ? prefs.downloadHeight.value
            : _playingQualityHeight(),
      );
      // 排上了才算这一集处理过：上面每条早退都不算，否则那一集永远没
      // 机会再自动缓存（冷启动 store 未就绪、或在移动网络下起播都会）。
      _autoCacheFor = index;
      await _trimAutoCache(ahead);
    } catch (_) {
      // 预缓存是机会性的：失败（权限、空间、解析不到地址）不能影响播放，
      // 也不打扰用户 —— 用户手动缓存时才会看到具体错误。
    }
  }

  /// 跟着播放进度丢掉自动缓存的旧集，只留「当前集之前 2×ahead」以后的。
  ///
  /// 只删 `auto == true` 的记录 —— 用户在缓存面板里手动下的集永远不动。
  Future<void> _trimAutoCache(int ahead) async {
    final cutoff = _index - ahead * 2;
    if (cutoff <= 0) return;
    final store = _downloadStore;
    try {
      final summaries = await store.dramas();
      for (final summary in summaries) {
        if (summary.drama.id != widget.bookId) continue;
        if (!hasCompleteEpisodeCatalogue(summary.drama.episodes)) continue;
        // 集记录里的 index 是「入队时的相对序号」，不能当全集位置用；
        // 目录 `drama.episodes` 的顺序才是权威的。
        final order = {
          for (final (position, episode) in summary.drama.episodes.indexed)
            episode.itemId: position,
        };
        for (final episode in summary.episodes) {
          if (!episode.auto) continue;
          final position = order[episode.itemId];
          if (position == null || position >= cutoff) continue;
          await store.removeEpisode(episode.itemId);
        }
      }
    } catch (_) {
      // 清理失败只影响磁盘占用，不影响播放与已缓存内容的可用性。
    }
  }

  /// 剩这么多时开始预热下一集：够把地址、媒体头和开头几秒缓冲好，
  /// 又不会早到让签名地址在预热的播放器里过期。
  static const _warmLead = Duration(seconds: 30);

  /// 当前集快播完时，在后台把下一集的播放器建好：取地址、打开媒体、
  /// 暂停着缓冲，不上屏。自然播完或点「下一集」时 [_loadVideo] 直接接管
  /// 它，省掉取地址和 create 两段等待。只预热紧挨着的一集，最多一个。
  void _updateWarmNext() {
    final player = _player;
    if (player == null || !_canPrefetch(_loadGeneration, player)) return;
    final next = widget.eps[_index + 1];
    if (_warm?.itemId == next.itemId) return;
    final total = player.duration;
    if (total <= Duration.zero || total - player.position > _warmLead) return;
    _dropWarm();
    final warm = _warm = _WarmEpisode(
      next.itemId,
      widget.playerFactory?.call() ?? NativePlayer(),
    );
    // 不在播放器自己的事件回调里销毁它。
    warm.errors = warm.player.errorStream.listen(
      (_) => scheduleMicrotask(() => _discardWarm(warm)),
    );
    warm.ready = () async {
      try {
        final (source, qualityHeight) = await _episodeSource(next);
        if (warm.dropped) return false;
        warm.source = source;
        warm.renditionQualityHeight = qualityHeight;
        await warm.player.create(source.url, source.keyHex);
        return !warm.dropped && warm.player.lastError == null;
      } catch (_) {
        return false;
      }
    }();
    unawaited(
      warm.ready.then((ok) {
        if (!ok) _discardWarm(warm);
      }),
    );
  }

  /// 预热失败是静默的：丢掉播放器和它用过的地址，切到这一集时按常规
  /// 链路重新取流（失败了还有 [_retrySilently] 兜底）。
  void _discardWarm(_WarmEpisode warm) {
    if (!identical(_warm, warm)) return;
    _sources.invalidate(warm.itemId);
    _dropWarm();
  }

  void _dropWarm() {
    final warm = _warm;
    if (warm == null) return;
    _warm = null;
    warm.dropped = true;
    unawaited(warm.errors?.cancel());
    // 和换集释放的播放器排在同一条队列里：新会话总在旧解码器释放后才建。
    _releases = Future.wait([
      _releases,
      warm.player.dispose(),
    ]).then<void>((_) {}).catchError((Object _) {});
  }

  /// 把 [itemId] 的预热播放器交给 [_loadVideo]；其他集的预热一律作废。
  _WarmEpisode? _takeWarm(String itemId) {
    final warm = _warm;
    if (warm == null || warm.itemId != itemId) {
      _dropWarm();
      return null;
    }
    _warm = null;
    unawaited(warm.errors?.cancel());
    return warm;
  }

  /// 还没出过画面的这一集失败时先静默重来，加载封面不撤：第一次换新地址，
  /// 第二次再换一档清晰度。CDN 偶发卡住、某一档流坏掉时，用户只是多等
  /// 一会儿，看不到「播放失败」。已经在播的集中途出错不在这里重来：那时
  /// 续播点还在异步落盘，重建会从旧进度开始。返回 true 表示已接手。
  bool _retrySilently({bool backoff = false}) {
    if (_silentRetriesLeft <= 0 ||
        DateTime.now().isAfter(_silentRetryUntil) ||
        _hasDisplayed ||
        _switchingSeries ||
        !mounted) {
      return false;
    }
    final second = _silentRetriesLeft == 1;
    _silentRetriesLeft--;
    final generation = _loadGeneration;
    void retry() {
      _serviceRetryTimer = null;
      if (!mounted || generation != _loadGeneration || _switchingSeries) return;
      // 静默重试也要换掉可能已经坏掉的预热与取流缓存：只 `refresh: true`
      // 会让 `_episodeSource` 重新取地址，但预热播放器仍留在 `_warm` 里，
      // 下次切集还会捡起它 —— CDN 偶发拒绝后就成了「换哪一集都失败」。
      _dropWarm();
      unawaited(
        _loadVideo(
          refresh: true,
          autoplay: _lastAutoplay,
          silent: true,
          avoidVariant: second ? _currentVariantName() : null,
        ),
      );
    }

    if (backoff) {
      _serviceRetryTimer?.cancel();
      _serviceRetryTimer = Timer(
        Duration(milliseconds: second ? 1500 : 500),
        retry,
      );
    } else {
      retry();
    }
    return true;
  }

  /// 当前地址对应的清晰度名；播的是上游默认流且不在档位表里时为 null。
  String? _currentVariantName() {
    final source = _currentSource;
    if (source == null) return null;
    for (final variant in source.variants) {
      if (variant.url == source.url) return variant.name;
    }
    return null;
  }

  /// 本集要播的地址：离线优先（官方 isOfflineVideo 语义），已缓存的集直接
  /// 读本地加密文件，文件被清掉时回退在线。在线时套用会话内记住的画质；
  /// [avoidVariant] 是刚失败的一档，换到相邻一档。返回地址与选中画质。
  Future<(EpisodeSource, int?)> _episodeSource(
    Chapter episode, {
    bool refresh = false,
    String? avoidVariant,
    PlayerLoadTrace? trace,
  }) async {
    // 失败排查：`address` 阶段几毫秒就结束、日志里又看不到 `/api/v1/videos`
    // 时，唯一能区分的是「哪一步先抛」。这里按步骤打点，最后一次打点之后
    // 抛出的异常就是原因。
    AppLog.d('src', 'begin itemId=${episode.itemId} refresh=$refresh');
    final offline = await _offlineSource(episode);
    if (offline != null) {
      trace?.source = 'offline';
      return (offline, null);
    }
    // 不再用 `connectivity_plus` 的结论把播放提前判死。
    //
    // 曾经这里在「插件说离线」时直接抛 OfflineEpisodeUnavailable，屏幕上是
    // 「此集尚未缓存 / 当前离线」。问题在于这个判断经常是假的：
    //   - 后端就在 127.0.0.1，取流走的是本机 Rust core，跟网卡形态无关；
    //   - Windows 上 connectivity_plus 会稳定回报 `none`（虚拟网卡、代理、
    //     插件订阅失效都会），一旦它翻转，之后每一集都在 3ms 内失败；
    //   - 预热也走这条链路，预热失败是静默的，于是先坏的是「下一集备好」，
    //     用户看到的是「播到某集之后，换哪一集都不行」。
    // 正确做法是照常发起请求，让真实的失败原因浮上来（连不上 / 超时 /
    // 上游报错各有各的文案），而不是替用户猜一个「没缓存」。
    final request = _sources.request(episode, refresh: refresh);
    trace?.source = request.origin.name;
    var online = await request.future;
    AppLog.d('src', '取流返回 url=${online.url}');
    int? qualityHeight;
    // 会话内记住的画质选择（官方=引擎当前档）：按画质名在本集自己
    // 的 variants 里找，找到就用，找不到回默认（#60：换下一集不
    // 应变回默认画质）。记忆由 [QualityMemory] 在 Feed 与播放页
    // 之间共享；只记名、不搬 variant 对象——variant 的 URL 属于
    // 它自己的集，搬过来会播错集的流。
    final chosenName = QualityMemory.nameFor(widget.bookId);
    if (chosenName != null) {
      for (final variant in online.variants) {
        if (variant.name == chosenName) {
          online = online.withVariant(variant);
          qualityHeight = variant.qualityHeight > 0
              ? variant.qualityHeight
              : null;
          break;
        }
      }
    }
    // 换档只为这一次起播，不写进 [QualityMemory]。
    if (avoidVariant != null) {
      if (fallbackVariant(online.variants, avoidVariant) case final variant?) {
        online = online.withVariant(variant);
        qualityHeight = variant.qualityHeight > 0
            ? variant.qualityHeight
            : null;
      }
    }
    return (
      await Bytevc2TranscodeService.playable(episode, online),
      qualityHeight,
    );
  }
}

class _WarmEpisode {
  _WarmEpisode(this.itemId, this.player);

  final String itemId;
  final NativePlayer player;
  EpisodeSource? source;
  int? renditionQualityHeight;

  /// create 走完：true = 可以接管。
  late final Future<bool> ready;
  StreamSubscription<Object>? errors;

  /// 已作废（换集、换档、离开页面），还在路上的预热步骤不再继续。
  bool dropped = false;
}
