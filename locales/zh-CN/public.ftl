## Public status page, its incident and archive pages, the subscribe flow and
## subscriber emails. Values are plain text: templates and emails escape them.

## Dates and numbers

month-1 = 1月
month-2 = 2月
month-3 = 3月
month-4 = 4月
month-5 = 5月
month-6 = 6月
month-7 = 7月
month-8 = 8月
month-9 = 9月
month-10 = 10月
month-11 = 11月
month-12 = 12月
month-short-1 = 1月
month-short-2 = 2月
month-short-3 = 3月
month-short-4 = 4月
month-short-5 = 5月
month-short-6 = 6月
month-short-7 = 7月
month-short-8 = 8月
month-short-9 = 9月
month-short-10 = 10月
month-short-11 = 11月
month-short-12 = 12月
date-month-year = { $year }年{ $month }
date-day = { $year }年{ $month }{ $day }日
date-stamp = { $year }年{ $month }{ $day }日 { $time } { $zone }
zone-abbr-cet = CET
zone-abbr-cest = CEST
zone-abbr-eet = EET
zone-abbr-eest = EEST
zone-abbr-wet = WET
zone-abbr-west = WEST
decimal-separator = .
percent = { $value }%
duration-seconds = { $n }秒
duration-minutes = { $n }分钟
duration-hours = { $n }小时
duration-days = { $n }天
duration-pair = { $major }{ $minor }
list-separator = 、
elapsed-ago = { $duration }前
starts-in = （{ $duration }后）

## Page chrome

status-word = 状态
status-title = { $name } 状态
skip-to-content = 跳到主要内容
title-status-suffix = 实时可用性与事件历史
title-archive-suffix = 过往事件与维护
rss-link-title = 事件（RSS）
rss-aria = 通过 RSS 订阅事件更新
rss-title = { $page }：事件
rss-description = 运行状态
rss-phase-investigating = 调查中
rss-phase-identified = 已定位
rss-phase-monitoring = 监控中
rss-phase-resolved = 已解决
rss-phase-postmortem = 事后复盘
source-code = 源代码（AGPL-3.0）
badge-operational = 正常
badge-recovering = 恢复中
badge-minor = 轻微中断
badge-maintenance = 维护中
badge-partial = 部分中断
badge-major = 严重中断
badge-degraded = 性能下降
badge-no-data = 无数据
powered-by = 技术支持：
licenses = 许可证
footer-updated = 更新时间：
back-to-status = ← 返回状态页
og-status-description = { $name } 的实时与历史状态：每个组件当前的可用性、进行中与近期的事件、计划维护窗口，以及邮件或 Webhook 更新。
og-incident-description = { $title }：当前阶段、开始与结束时间，以及 { $page }页上发布的每一条更新。
og-incident-description-affecting = { $title }，影响 { $component }：当前阶段、开始与结束时间，以及 { $page }页上发布的每一条更新。
og-archive-description = { $page }页上发布的全部事件与维护窗口，按月分组，列出受影响的组件、各自的开始与结束时间，以及发布的更新。

## Status labels

overall-operational = 所有系统运行正常
overall-maintenance = 正在维护
overall-recovering = 服务正在恢复
overall-minor = 服务轻微中断
overall-partial = 部分系统中断
overall-major = 系统严重中断
overall-aria-operational = 所有系统运行正常
overall-aria-maintenance = 正在维护
overall-aria-recovering = 服务正在恢复
overall-aria-minor = 服务轻微中断
overall-aria-partial = 部分系统中断
overall-aria-major = 系统严重中断
state-operational = 正常运行
state-degraded = 性能下降
state-partial-outage = 部分中断
state-major-outage = 严重中断
state-maintenance = 维护中
state-no-data = 无数据
phase-investigating = 调查中
phase-identified = 已定位
phase-monitoring = 监控中
phase-resolved = 已解决
phase-postmortem = 事后复盘
auto-title = { $component }：{ $status }
auto-title-down = 不可用
auto-title-degraded = 性能下降
auto-title-error = 异常
auto-title-generic = 服务中断
auto-update-detected = 自动检测：监控检查失败。
auto-update-recovered = 自动解决：监控检查已恢复正常。
auto-update-investigating = 我们正在调查此事件。
auto-update-resolved = 此事件已解决。
auto-update-monitor-deleted = 监控已移除，此事件已关闭。

## Status page

last-checked = 最近检查：
active-incidents-heading =
    { $count ->
       *[other] 进行中的事件
    }
incident-started = 开始于
view-incident = 查看事件 →
maintenance-heading = 计划维护
maintenance-in-progress = 进行中
maintenance-upcoming = 即将进行
maintenance-completed = 已完成
maintenance-latest-update = 最新更新
maintenance-starts = 开始于
maintenance-ends = 结束于
maintenance-affects = 影响
legend-label = 颜色说明：每日停机时长
legend-no-downtime = 无停机
legend-brief = 少于20分钟
legend-outage = 20–60分钟
legend-extended = 1小时及以上
legend-partial-note = 部分中断按其时长的30%计入颜色，性能下降不计入。
group-other = 其他
component-uptime-history = 可用性历史
component-uptime-history-sr = （{ $name }，在新标签页中打开）
card-components =
    { $count ->
       *[other] { $count }个组件
    }
card-show-components = 显示组件
day-strip-label = { $name } 最近90天的每日状态历史。使用方向键切换日期。
day-ago =
    { $days ->
        [0] 今天
       *[other] { $days }天前
    }
strip-start = 90天前
strip-uptime = 可用率
strip-today = 今天
uptime-none = —
history-summary-no-data = { $days }天，无数据
history-summary-clean = { $days }天，无事件
history-summary-degraded = { $days }天，{ $degraded }天性能下降
history-summary-outages = { $days }天，{ $outages }天中断，{ $degraded }天性能下降
no-components = 尚未配置任何公开组件。
history-heading = 历史（30天）
history-tabs-label = 显示
history-tab =
    { $tab ->
        [incidents] 事件
        [maintenance] 维护
       *[all] 全部
    }
history-none =
    { $tab ->
        [incidents] 过去30天内没有已解决的事件。
        [maintenance] 过去30天内没有已完成的维护。
       *[all] 过去30天内没有已解决的事件或已完成的维护。
    }
history-none-recent =
    { $tab ->
        [incidents] 过去7天内没有已解决的事件。
        [maintenance] 过去7天内没有已完成的维护。
       *[all] 过去7天内没有已解决的事件或已完成的维护。
    }
history-earlier =
    { $tab ->
        [incidents] 更早的{ $count }个事件
        [maintenance] 更早的{ $count }个维护窗口
       *[all] 更早的{ $count }条记录
    }
history-full = 完整历史 →
history-older = 更早的记录 →
past-incident-count =
    { $count ->
       *[other] { $count }个事件
    }
past-components-more = { $names } 及另外{ $count }个
popover-no-downtime = 当天无停机记录。
popover-related = 相关
popover-maintenance = 维护：{ $title }

## Incidents

incident-ongoing = 进行中
incident-ended = 结束于
incident-duration = 持续时间
incident-updates = 更新
incident-no-updates = 此事件尚未发布任何更新。
postmortem-heading = 事后复盘
postmortem-summary = 摘要
postmortem-root-cause = 根本原因
postmortem-impact = 影响
postmortem-action-items = 改进措施
postmortem-published = 发布于
archive-heading =
    { $tab ->
        [incidents] 事件历史
        [maintenance] 维护历史
       *[all] 历史记录
    }
archive-empty =
    { $tab ->
        [incidents] 暂无事件记录。
        [maintenance] 暂无维护记录。
       *[all] 暂无记录。
    }

## Subscribe dialog

subscribe-title = 订阅更新
subscribe-close = 关闭
subscribe-lead = 本页面发布事件或维护更新时，我们会通知您。
subscribe-method = 接收方式
subscribe-email = 邮件
subscribe-webhook = Webhook
subscribe-email-label = 邮箱地址
subscribe-webhook-label = Webhook URL
subscribe-webhook-hint = 我们会先发送一次验证 POST 请求，之后每次更新时发送 JSON。
subscribe-submit = 订阅
subscribe-privacy = 仅用于发送本页面的更新，可随时退订。
subscribe-feed-prompt = 更喜欢订阅源？

## Subscribe flow

notice-copy = 复制
notice-copied = 已复制
notice-copy-aria = 复制到剪贴板
notice-back = ← 返回状态页
notice-page-not-found = 页面不存在
notice-page-not-found-body = 此状态页不可用。
notice-check-address = 请检查地址
notice-invalid-email = 这似乎不是有效的邮箱地址。
notice-blocked-email = 此地址不能用于订阅。
email-risk-disposable = 这看起来是临时邮箱地址。请使用在我们发送告警时您仍能收到邮件的地址。
email-risk-no-mx = 该域名不接收邮件，我们将无法联系到您。请检查拼写。
notice-almost-there = 即将完成
notice-check-inbox = 请查收邮件，点击其中的确认链接完成订阅。
notice-link-expired = 链接已失效
notice-link-expired-body = 此确认链接无效、已过期或已被使用。
notice-subscribed = 订阅成功
notice-subscribed-body = 此页面的状态发生变化时，我们会通知您。
notice-check-url = 请检查 URL
notice-invalid-url = 请输入有效的 https:// Webhook URL。
notice-unreachable = 无法访问您的端点
notice-unreachable-body = 我们无法向该 URL 发送验证 POST 请求。请确认它接受 HTTPS POST 并返回 2xx，然后重试。
notice-webhook-subscribed = 已订阅
notice-webhook-subscribed-body = 您的端点已通过验证。请保存此签名密钥，我们用它为请求签名，供您验证：
unsubscribe-title = 退订
unsubscribe-prompt = 不再向此地址发送状态更新？您可以随时重新订阅。
unsubscribed-title = 已退订
unsubscribed-body = 您将不再收到此状态页的任何更新。现在可以关闭此页面。
unsubscribe-invalid-title = 链接无效
unsubscribe-invalid-body = 此链接无效或已过期。

## Subscriber emails

email-fallback-page-name = 状态页
email-confirm-subject = 确认订阅 { $page }
email-confirm-heading = 确认您的订阅
email-confirm-preheader = 只需点击一下，状态更新就会发送到这里。
email-confirm-intro = 您申请在 { $site } 接收 { $page } 的状态更新。
email-confirm-lead = 您申请接收 { $page } 的状态更新。确认此地址后，更新将发送到这里。
email-confirm-cta = 确认此地址，开始接收通知：
email-confirm-button = 确认订阅
email-confirm-expiry = 此链接将在{ $hours }小时后过期，且只能使用一次。
email-confirm-not-you = 如果这不是您本人的操作，可以一键移除此地址：
email-confirm-footnote = 不是您本人申请的？{ $remove }，我们将不会向它发送任何内容。
email-confirm-remove = 移除此地址
email-status-line = 状态：{ $phase }
email-outage-affected = { $count }个组件受影响
email-outage-names-more = { $names } 及另外{ $count }个
email-outage-since = 自 { $at } 起
email-outage-started-lead = 检查自 { $at } 起开始失败。目前受影响的有：
email-outage-resolved-lead = 所有受影响的组件均已恢复。持续{ $duration }，从 { $from } 到 { $to }。
email-outage-down = 不可用
email-outage-degraded = 性能下降
email-outage-was-down = 中断{ $duration }
email-maintenance-scheduled = 计划维护
email-maintenance-completed = 维护已完成
email-maintenance-subject = [{ $page }] { $heading }：{ $title }
email-maintenance-update = 维护更新
email-maintenance-when = 时间：{ $window }
email-maintenance-window = 时间窗口
email-maintenance-ran = 实际时间
email-view-page = 查看状态页：
email-view-page-button = 查看状态页
email-unsubscribe = 退订
email-unsubscribe-text = 退订：
email-footnote = 您收到此邮件是因为您订阅了 { $page }。{ $unsubscribe }。
email-credit = 状态页由 uptimepage 提供，您的项目也可免费使用

## Private page sign-in

access-title = 此页面为私密页面
access-lead = 使用工作邮箱登录，查看 { $page } 的状态。
access-email-label = 邮箱地址
access-send = 通过邮件发送验证码
access-or = 或
access-passkey = 使用通行密钥登录
access-fine = 如果此地址有权打开该页面，验证码已在发送途中。否则不会发送任何内容。
access-check-title = 请查收邮件
access-sent = 如果 { $email } 有权打开此页面，我们已向其发送验证码。验证码只能使用一次，将在{ $minutes }分钟后过期。
access-code-label = 验证码
access-sign-in = 登录
access-one-try = 只有一次机会。如果失败，同一封邮件中的链接仍然有效。
access-again = 重新发送
access-other = 使用其他邮箱
access-no-mail = 几分钟后仍未收到邮件？请让与您分享此页面的人确认您的地址在名单上。
access-pk-title = 下次跳过验证码？
access-pk-lead = 在密码管理器或此设备上保存通行密钥。下次用它登录，无需邮件。
access-pk-save = 保存通行密钥
access-pk-skip = 暂不
access-pk-failed = 无法保存该通行密钥。您仍处于登录状态。
access-ref-title = 验证码无效
access-ref-lead = 每个验证码只能使用一次。请重新获取，或使用同一封邮件中的链接。
access-ref-again = 发送新验证码
access-confirm-title = 打开 { $page }
access-confirm-lead = 以 { $email } 的身份继续？
access-confirm-button = 继续
access-invalid-title = 该链接无效
access-invalid-lead = 链接已被使用、已过期，或已发送了更新的链接。请重新获取验证码。
access-passkey-refused = 该通行密钥无法在此使用。请改用邮箱登录。
access-passkey-recheck = 距上次验证已有一段时间。请再确认一次邮箱，以继续使用通行密钥。
access-bad-email = 请输入您的邮箱地址。
access-bad-code = 这不是有效的验证码。验证码由6位字母和数字组成；本次输入未消耗验证码，请重试。
access-signed-as = 已登录为
access-sign-out = 退出登录
access-lead-password = 输入页面密码，查看 { $page } 的状态。
access-or-password = 或使用页面密码
access-password-label = 页面密码
access-password-open = 打开
access-password-hint = 请向与您分享此页面的人索取密码。
access-password-wrong = 密码不正确。
access-password-throttled = 您所在网络的错误尝试次数过多。请在{ $minutes }分钟后重试。
access-signed-password = 已使用页面密码登录
subscribe-as-lead = 事件开始、变化或结束时，通过邮件通知您。
subscribe-as-note = 如果您失去此页面的访问权限，通知会自动停止。
subscribe-password-note = 我们会先发送一封确认邮件。如果页面密码变更，请使用新密码重新订阅。
notice-subscribed-as-body = 此页面的更新现在将发送至 { $email }。

## Private page sign-in email

email-access-subject = 您的 { $page } 验证码
email-access-heading = 登录
email-access-preheader = 一次性验证码，{ $minutes }分钟内有效。
email-access-lead = 这是您打开 { $page } 的验证码。请在发起请求的标签页中输入：
email-access-link = 或通过此邮件打开页面：
email-access-button = 打开 { $page }
email-access-expiry = 验证码和链接将在{ $minutes }分钟后过期，且只能使用一次。
email-access-not-you = 如果您并未请求打开此页面，请忽略此邮件。
