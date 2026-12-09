use std::rc::Rc;

use gpui_kit::*;

pub(crate) const PLAYER: &str = "Player";
pub(crate) const INFO: &str = "Info";
pub(crate) const RELATED: &str = "RelatedVideos";
pub(crate) const COMMENTS: &str = "CommentList";
pub(crate) const PLAYLIST: &str = "Playlist";

actions!(
    player,
    [
        /// 播放 / 暂停
        TogglePlayback,
        /// 后退 5 秒
        SeekBack,
        /// 从头播放
        Restart,
        /// 上一个视频
        PreviousVideo,
        /// 下一个视频
        NextVideo,
        /// 减速
        SpeedDown,
        /// 加速
        SpeedUp,
        /// 上一个分P
        PreviousPage,
        /// 下一个分P
        NextPage,
        /// 静音
        ToggleMute,
        /// 全屏
        ToggleFullscreen,
        /// 视频信息
        ToggleInfo,
        /// 展开 / 收起简介
        ToggleDescription,
        /// 点赞 / 长按一键三连
        LikeVideo,
        /// 开关信息栏
        TogglePanel,
        /// 评论
        ToggleComments,
        /// 播放列表
        TogglePlaylist,
        /// 写评论
        WriteComment,
        /// 弹幕开关
        ToggleDanmaku,
        /// 字幕开关
        ToggleSubtitles,
        /// 重新加载
        Reload,
        /// 回到主窗口
        SwitchToMain,
        /// 键盘浏览信息栏
        TogglePanelNavigation,
        /// 打开视频 UP 主主页
        OpenVideoAuthor,
        /// 上一个相关推荐
        PreviousRelated,
        /// 下一个相关推荐
        NextRelated,
        /// 播放相关推荐
        PlayRelated,
        /// 在新标签页播放相关推荐
        PlayRelatedInNewTab,
        /// 打开相关推荐 UP 主主页
        OpenRelatedAuthor,
        /// 加入播放列表
        AddToPlaylist,
        /// 上一个播放列表项
        PreviousPlaylistEntry,
        /// 下一个播放列表项
        NextPlaylistEntry,
        /// 收起分支或跳到父节点
        PlaylistParent,
        /// 展开分支或跳到第一个子节点
        PlaylistChild,
        /// 播放选中项
        PlayPlaylistEntry,
        /// 移出播放列表
        RemovePlaylistEntry,
        /// 从此处开分支
        StartPlaylistBranch,
        /// 上一条评论
        PreviousComment,
        /// 下一条评论
        NextComment,
        /// 展开回复
        ExpandReplies,
        /// 展开 / 收起评论
        ToggleCommentExpand,
        /// 点赞评论
        LikeComment,
        /// 打开评论图片
        OpenCommentImage,
        /// 返回评论列表
        BackComments,
        /// 关闭当前标签页
        CloseTab,
        /// 下一个标签页
        NextTab,
        /// 上一个标签页
        PreviousTab,
        /// 返回上一级
        CloseCommentThread,
    ]
);

struct Command {
    keys: &'static str,
    context: &'static str,
    action: fn() -> Box<dyn Action>,
}

const COMMANDS: &[Command] = &[
    Command {
        keys: "space",
        context: PLAYER,
        action: || Box::new(TogglePlayback),
    },
    Command {
        keys: "left",
        context: PLAYER,
        action: || Box::new(SeekBack),
    },
    Command {
        keys: "0",
        context: PLAYER,
        action: || Box::new(Restart),
    },
    Command {
        keys: "shift-left",
        context: PLAYER,
        action: || Box::new(SpeedDown),
    },
    Command {
        keys: "shift-right",
        context: PLAYER,
        action: || Box::new(SpeedUp),
    },
    Command {
        // Shift+[ arrives as the symbol itself: the platform folds the shift
        // into the keysym and drops the modifier, so `shift-[` never matches.
        keys: "{",
        context: PLAYER,
        action: || Box::new(PreviousPage),
    },
    Command {
        keys: "}",
        context: PLAYER,
        action: || Box::new(NextPage),
    },
    Command {
        keys: "<",
        context: PLAYER,
        action: || Box::new(PreviousVideo),
    },
    Command {
        keys: ">",
        context: PLAYER,
        action: || Box::new(NextVideo),
    },
    Command {
        keys: "m",
        context: PLAYER,
        action: || Box::new(ToggleMute),
    },
    Command {
        keys: "f",
        context: PLAYER,
        action: || Box::new(ToggleFullscreen),
    },
    Command {
        keys: "x",
        context: PLAYER,
        action: || Box::new(ToggleInfo),
    },
    Command {
        keys: "e",
        context: INFO,
        action: || Box::new(ToggleDescription),
    },
    Command {
        keys: "u",
        context: INFO,
        action: || Box::new(LikeVideo),
    },
    Command {
        keys: "c",
        context: PLAYER,
        action: || Box::new(ToggleComments),
    },
    Command {
        keys: "v",
        context: PLAYER,
        action: || Box::new(TogglePlaylist),
    },
    Command {
        keys: "z",
        context: PLAYER,
        action: || Box::new(TogglePanel),
    },
    Command {
        keys: "/",
        context: PLAYER,
        action: || Box::new(WriteComment),
    },
    Command {
        keys: "d",
        context: PLAYER,
        action: || Box::new(ToggleDanmaku),
    },
    Command {
        keys: "t",
        context: PLAYER,
        action: || Box::new(ToggleSubtitles),
    },
    Command {
        keys: "r",
        context: PLAYER,
        action: || Box::new(Reload),
    },
    Command {
        keys: "s",
        context: PLAYER,
        action: || Box::new(SwitchToMain),
    },
    Command {
        keys: "i",
        context: PLAYER,
        action: || Box::new(TogglePanelNavigation),
    },
    Command {
        keys: "a",
        context: PLAYER,
        action: || Box::new(OpenVideoAuthor),
    },
    Command {
        keys: "k",
        context: RELATED,
        action: || Box::new(PreviousRelated),
    },
    Command {
        keys: "j",
        context: RELATED,
        action: || Box::new(NextRelated),
    },
    Command {
        keys: "o",
        context: RELATED,
        action: || Box::new(PlayRelated),
    },
    Command {
        keys: "shift-o",
        context: RELATED,
        action: || Box::new(PlayRelatedInNewTab),
    },
    Command {
        keys: "a",
        context: RELATED,
        action: || Box::new(OpenRelatedAuthor),
    },
    Command {
        keys: "n",
        context: RELATED,
        action: || Box::new(AddToPlaylist),
    },
    Command {
        keys: "k",
        context: PLAYLIST,
        action: || Box::new(PreviousPlaylistEntry),
    },
    Command {
        keys: "j",
        context: PLAYLIST,
        action: || Box::new(NextPlaylistEntry),
    },
    Command {
        keys: "h",
        context: PLAYLIST,
        action: || Box::new(PlaylistParent),
    },
    Command {
        keys: "l",
        context: PLAYLIST,
        action: || Box::new(PlaylistChild),
    },
    Command {
        keys: "o",
        context: PLAYLIST,
        action: || Box::new(PlayPlaylistEntry),
    },
    Command {
        keys: "delete",
        context: PLAYLIST,
        action: || Box::new(RemovePlaylistEntry),
    },
    Command {
        keys: "b",
        context: PLAYLIST,
        action: || Box::new(StartPlaylistBranch),
    },
    Command {
        keys: "k",
        context: COMMENTS,
        action: || Box::new(PreviousComment),
    },
    Command {
        keys: "j",
        context: COMMENTS,
        action: || Box::new(NextComment),
    },
    Command {
        keys: "l",
        context: COMMENTS,
        action: || Box::new(ExpandReplies),
    },
    Command {
        keys: "e",
        context: COMMENTS,
        action: || Box::new(ToggleCommentExpand),
    },
    Command {
        keys: "u",
        context: COMMENTS,
        action: || Box::new(LikeComment),
    },
    Command {
        keys: "o",
        context: COMMENTS,
        action: || Box::new(OpenCommentImage),
    },
    Command {
        keys: "h",
        context: COMMENTS,
        action: || Box::new(BackComments),
    },
    Command {
        keys: "ctrl-w",
        context: PLAYER,
        action: || Box::new(CloseTab),
    },
    Command {
        keys: "tab",
        context: PLAYER,
        action: || Box::new(NextTab),
    },
    Command {
        keys: "shift-tab",
        context: PLAYER,
        action: || Box::new(PreviousTab),
    },
    Command {
        keys: "?",
        context: PLAYER,
        action: || Box::new(rigili_core::ShowShortcuts),
    },
    Command {
        keys: "e",
        context: PLAYER,
        action: || Box::new(CloseCommentThread),
    },
];

fn binding_predicate(context: &str) -> KeyBindingContextPredicate {
    let source = format!("{context} && !{}", rigili_core::TEXT_INPUT_CONTEXT);
    KeyBindingContextPredicate::parse(&source).expect("static key context")
}

pub fn bind(cx: &mut App) {
    let bindings = COMMANDS
        .iter()
        .map(|command| {
            KeyBinding::load(
                command.keys,
                (command.action)(),
                Some(Rc::new(binding_predicate(command.context))),
                false,
                None,
                cx,
            )
            .expect("static keystroke")
        })
        .collect::<Vec<_>>();
    cx.bind_keys(bindings);
}

pub fn rows(cx: &App) -> Vec<(String, String)> {
    let documents = cx.action_documentation();
    COMMANDS
        .iter()
        .filter(|command| shows_in_help(command))
        .map(|command| {
            let action = (command.action)();
            let label = documents
                .get(action.name())
                .copied()
                .unwrap_or_else(|| action.name());
            (rigili_core::display_keys(command.keys), label.to_owned())
        })
        .collect()
}

fn shows_in_help(command: &Command) -> bool {
    !matches!(command.context, RELATED | COMMENTS | PLAYLIST)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use gpui_kit::{KeyBinding, KeyBindingContextPredicate, KeyContext, Keystroke, Modifiers};

    use super::{
        COMMANDS, COMMENTS, INFO, PLAYLIST, PLAYER, RELATED, binding_predicate, shows_in_help,
    };

    #[test]
    fn commands_parse_and_do_not_conflict() {
        let mut seen = BTreeSet::new();

        for command in COMMANDS {
            assert!(
                Keystroke::parse(command.keys).is_ok(),
                "invalid keystroke: {}",
                command.keys
            );
            assert!(
                KeyBindingContextPredicate::parse(command.context).is_ok(),
                "invalid context: {}",
                command.context
            );
            assert!(
                seen.insert((command.keys, command.context)),
                "duplicate binding: {} in {}",
                command.keys,
                command.context
            );
        }

        assert!(COMMANDS.iter().all(|command| {
            command.context == PLAYER
                || command.context == INFO
                || command.context == RELATED
                || command.context == COMMENTS
                || command.context == PLAYLIST
        }));
    }

    #[test]
    fn like_comment_is_bound_to_u_in_the_comment_list() {
        let command = COMMANDS
            .iter()
            .find(|command| command.context == COMMENTS && command.keys == "u")
            .expect("u is bound to the comment list");
        assert_eq!((command.action)().name(), "player::LikeComment");
    }

    #[test]
    fn e_toggles_comment_expansion_in_the_comment_list() {
        let command = COMMANDS
            .iter()
            .find(|command| command.context == COMMENTS && command.keys == "e")
            .expect("e is bound to the comment list");
        assert_eq!(
            (command.action)().name(),
            "player::ToggleCommentExpand"
        );
    }

    #[test]
    fn comment_commands_only_apply_while_the_comment_list_is_focused() {
        let player = KeyContext::parse(PLAYER).expect("player context");
        let comments = KeyContext::parse(COMMENTS).expect("comments context");
        let comment_commands = COMMANDS
            .iter()
            .filter(|command| command.context == COMMENTS)
            .collect::<Vec<_>>();
        assert_eq!(comment_commands.len(), 7);

        for command in comment_commands {
            let predicate = binding_predicate(command.context);
            assert!(
                predicate.depth_of(std::slice::from_ref(&player)).is_none(),
                "{} must not reach the player context",
                command.keys
            );
            assert!(
                predicate
                    .depth_of(&[player.clone(), comments.clone()])
                    .is_some(),
                "{} must reach the comments context",
                command.keys
            );
        }
    }

    #[test]
    fn playlist_commands_only_apply_while_the_playlist_is_focused() {
        let player = KeyContext::parse(PLAYER).expect("player context");
        let playlist = KeyContext::parse(PLAYLIST).expect("playlist context");
        let playlist_commands = COMMANDS
            .iter()
            .filter(|command| command.context == PLAYLIST)
            .collect::<Vec<_>>();
        assert_eq!(playlist_commands.len(), 7);

        for command in playlist_commands {
            let predicate = binding_predicate(command.context);
            assert!(
                predicate.depth_of(std::slice::from_ref(&player)).is_none(),
                "{} must not reach the player context",
                command.keys
            );
            assert!(
                predicate
                    .depth_of(&[player.clone(), playlist.clone()])
                    .is_some(),
                "{} must reach the playlist context",
                command.keys
            );
        }
    }

    #[test]
    fn the_related_author_binding_outranks_the_video_author_binding() {
        let player = KeyContext::parse(PLAYER).expect("player context");
        let related = KeyContext::parse(RELATED).expect("related context");
        let stack = [player, related];
        let depth = |keys: &str, context: &str| {
            COMMANDS
                .iter()
                .find(|command| command.keys == keys && command.context == context)
                .map(|command| binding_predicate(command.context).depth_of(&stack))
                .expect("binding")
                .expect("context depth")
        };

        assert!(depth("a", RELATED) > depth("a", PLAYER));
    }

    #[test]
    fn the_info_description_binding_outranks_the_player_binding() {
        let player = KeyContext::parse(PLAYER).expect("player context");
        let info = KeyContext::parse(INFO).expect("info context");
        let stack = [player, info];
        let depth = |keys: &str, context: &str| {
            COMMANDS
                .iter()
                .find(|command| command.keys == keys && command.context == context)
                .map(|command| binding_predicate(command.context).depth_of(&stack))
                .expect("binding")
                .expect("context depth")
        };

        assert!(depth("e", INFO) > depth("e", PLAYER));
    }

    #[test]
    fn related_commands_only_apply_while_the_related_list_is_focused() {
        let player = KeyContext::parse(PLAYER).expect("player context");
        let related = KeyContext::parse(RELATED).expect("related context");
        let related_commands = COMMANDS
            .iter()
            .filter(|command| command.context == RELATED)
            .collect::<Vec<_>>();
        assert_eq!(related_commands.len(), 6);

        for command in related_commands {
            let predicate = binding_predicate(command.context);
            assert!(
                predicate.depth_of(std::slice::from_ref(&player)).is_none(),
                "{} must not reach the player context",
                command.keys
            );
            assert!(
                predicate
                    .depth_of(&[player.clone(), related.clone()])
                    .is_some(),
                "{} must reach the related context",
                command.keys
            );
        }

        let open = COMMANDS
            .iter()
            .find(|command| command.keys == "o" && command.context == RELATED)
            .expect("related open binding");
        assert_eq!(open.context, RELATED);
    }

    #[gpui_kit::test]
    fn every_command_has_a_documented_action(cx: &mut gpui_kit::TestAppContext) {
        let documents = cx.update(|cx| cx.action_documentation().clone());
        for command in COMMANDS {
            let action = (command.action)();
            assert!(
                documents.contains_key(action.name()),
                "missing documentation for {}",
                action.name()
            );
        }

        let rows = cx.update(|cx| super::rows(cx));
        let visible = COMMANDS.iter().filter(|command| shows_in_help(command)).count();
        assert_eq!(rows.len(), visible);
        assert!(
            rows.iter()
                .all(|(keys, label)| !keys.is_empty() && !label.is_empty())
        );
    }

    #[test]
    fn right_arrow_stays_with_the_video_surface() {
        assert!(!COMMANDS
            .iter()
            .any(|command| command.keys == "right" && command.context == PLAYER));
    }

    #[gpui_kit::test]
    fn the_info_tabs_share_the_xcv_row(cx: &mut gpui_kit::TestAppContext) {
        let documents = cx.update(|cx| cx.action_documentation().clone());
        let label = |keys: &str| {
            let command = COMMANDS
                .iter()
                .find(|command| command.context == PLAYER && command.keys == keys)
                .expect("player binding");
            *documents
                .get((command.action)().name())
                .expect("documented action")
        };

        assert_eq!(label("x"), "视频信息");
        assert_eq!(label("c"), "评论");
        assert_eq!(label("v"), "播放列表");
        assert_eq!(label("t"), "字幕开关");
        assert_eq!(label("z"), "开关信息栏");
    }

    #[gpui_kit::test]
    fn page_shortcuts_match_the_shifted_symbol(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let page_commands = COMMANDS
            .iter()
            .filter(|command| matches!(command.keys, "{" | "}"))
            .collect::<Vec<_>>();
        assert_eq!(page_commands.len(), 2);

        for command in page_commands {
            let typed = Keystroke {
                key: command.keys.to_owned(),
                key_char: Some(command.keys.to_owned()),
                modifiers: Modifiers::none(),
            };
            let binding = cx
                .update(|cx| {
                    KeyBinding::load(command.keys, (command.action)(), None, false, None, cx)
                })
                .expect("static keystroke");
            assert_eq!(
                binding.match_keystrokes(&[typed]),
                Some(false),
                "{} does not match the keystroke the platform reports",
                command.keys
            );
        }
    }

    #[test]
    fn stands_down_while_a_text_input_is_focused() {
        let predicate = binding_predicate(PLAYER);
        let player = KeyContext::parse(PLAYER).expect("player context");
        let input = KeyContext::parse(rigili_core::TEXT_INPUT_CONTEXT).expect("text input context");

        assert!(predicate.depth_of(std::slice::from_ref(&player)).is_some());
        assert!(predicate.depth_of(&[player, input]).is_none());
    }
}
