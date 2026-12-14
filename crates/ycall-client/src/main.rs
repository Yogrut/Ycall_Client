use gpui_kit::component::input::{Input, InputState};
use gpui_kit::gpui::*;
use gpui_kit::prelude::FluentBuilder;
use std::{path::PathBuf, time::Duration};
use ycall_core::{Bookmark, ChannelKind, Command, Connection, Status};

struct Desktop {
    directory: PathBuf,
    bookmarks: Vec<Bookmark>,
    connection: Option<Connection>,
    status: Option<Status>,
    poll: Option<Task<()>>,
    notice: String,
    bookmark_draft: Option<[Entity<InputState>; 6]>,
    channel_draft: Option<(String, Entity<InputState>)>,
    pending_chat: Option<String>,
}

impl Desktop {
    fn new(directory: PathBuf) -> Self {
        let (bookmarks, notice) = ycall_core::load_bookmarks(&directory);
        Self {
            directory,
            bookmarks,
            connection: None,
            status: None,
            poll: None,
            notice,
            bookmark_draft: None,
            channel_draft: None,
            pending_chat: None,
        }
    }

    fn add_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.bookmark_draft = Some(std::array::from_fn(|index| {
            cx.new(|cx| InputState::new(window, cx).masked(matches!(index, 3 | 5)))
        }));
        cx.notify();
    }

    fn save_bookmark(&mut self, cx: &mut Context<Self>) {
        let Some(fields) = self.bookmark_draft.as_ref() else {
            return;
        };
        let [name, address, nickname, password, channel, channel_password] =
            fields.each_ref().map(|field| field.read(cx).value());
        let result = (|| {
            ycall_core::origin(address.trim())?;
            if name.trim().is_empty() || nickname.trim().is_empty() {
                return Err("请输入书签名称和昵称".into());
            }
            let credentials = if password.is_empty() && channel_password.is_empty() {
                String::new()
            } else {
                ycall_core::credentials(ycall_core::platform(), &password, &channel_password)?
            };
            let bookmark = Bookmark {
                id: ycall_core::bookmark_id(),
                name: name.trim().to_owned(),
                address: address.trim().to_owned(),
                nickname: nickname.trim().to_owned(),
                default_channel: channel.trim().to_owned(),
                credentials,
            };
            ycall_core::save_bookmark(&self.directory, bookmark)
        })();
        match result {
            Ok(bookmarks) => {
                self.bookmarks = bookmarks;
                self.bookmark_draft = None;
            }
            Err(error) => self.notice = error,
        }
        cx.notify();
    }

    fn connect(&mut self, index: usize, cx: &mut Context<Self>) {
        let result = ycall_core::bookmark_options(&self.bookmarks[index], ycall_core::platform())
            .and_then(|options| Connection::start(self.directory.clone(), options));
        match result {
            Ok(connection) => {
                self.connection = Some(connection);
                self.status = None;
                self.channel_draft = None;
                self.pending_chat = None;
                self.notice = "正在连接".into();
                self.poll = Some(cx.spawn(async move |weak, cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(80))
                            .await;
                        if !weak
                            .update(cx, |view, cx| view.poll_connection(cx))
                            .unwrap_or(false)
                        {
                            break;
                        }
                    }
                }));
            }
            Err(err) => self.notice = err,
        }
        cx.notify();
    }

    fn poll_connection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(connection) = &self.connection else {
            return false;
        };
        if let Some(status) =
            connection.status_since(self.status.as_ref().map_or(0, |s| s.revision))
        {
            let previous_reply = self.status.as_ref().and_then(|s| s.chat_reply);
            if status.chat_reply != previous_reply
                && let Some((_, ok)) = status.chat_reply
                && let Some(sent) = self.pending_chat.take()
                && ok
                && let Some((channel, input)) = &self.channel_draft
                && channel == status.channel_id()
                && input.read(cx).value().as_str() == sent
            {
                self.channel_draft = None;
            }
            self.notice = status.message.clone();
            let active = status.phase != "disconnected";
            if !active {
                self.pending_chat = None;
            }
            self.status = Some(status);
            cx.notify();
            return active;
        }
        true
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.poll = None;
        self.connection = None;
        self.status = None;
        self.notice.clear();
        self.channel_draft = None;
        self.pending_chat = None;
        cx.notify();
    }

    fn send_chat(&mut self, cx: &mut Context<Self>) {
        let (Some(connection), Some((channel, input))) = (&self.connection, &self.channel_draft)
        else {
            return;
        };
        let text = input.read(cx).value().to_string();
        if self.pending_chat.is_some() || text.trim().is_empty() {
            return;
        }
        match connection.send(Command::Text {
            channel: channel.clone(),
            text: text.clone(),
        }) {
            Ok(()) => self.pending_chat = Some(text),
            Err(err) => self.notice = err,
        }
        cx.notify();
    }

    fn channel_chat(&mut self, channel: &str, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (_, input) = self.channel_draft.get_or_insert_with(|| {
            (
                channel.into(),
                cx.new(|cx| InputState::new(window, cx).placeholder("发送频道消息")),
            )
        });
        let history = div()
            .id("channel-messages")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .children(
                self.status
                    .iter()
                    .flat_map(|s| s.messages.iter())
                    .map(|message| {
                        div()
                            .py_2()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(message.nickname.clone()),
                            )
                            .child(div().child(message.text.clone()))
                    }),
            );
        let send = div()
            .id("send-channel-message")
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(0x005deb))
            .text_color(rgb(0xe6eaef))
            .when(self.pending_chat.is_none(), |button| {
                button
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.send_chat(cx)))
            })
            .child(if self.pending_chat.is_some() {
                "发送中"
            } else {
                "发送"
            });
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(history)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Input::new(input)))
                    .child(send),
            )
    }
}

fn panel() -> Div {
    div().bg(rgb(0x25272a)).rounded_lg()
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rail = div()
            .w(px(60.))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .py_2()
            .border_1()
            .border_color(rgb(0x383b40))
            .rounded_lg()
            .child(
                div()
                    .size(px(36.))
                    .rounded_md()
                    .bg(rgb(0x005deb))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child("Y"),
            );
        for (index, bookmark) in self.bookmarks.iter().enumerate() {
            let name: String = bookmark.name.chars().take(2).collect();
            rail = rail.child(
                div()
                    .id(("bookmark", index))
                    .size(px(36.))
                    .rounded_md()
                    .bg(rgb(0x30343a))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_click(cx.listener(move |this, _, _, cx| this.connect(index, cx)))
                    .child(name),
            );
        }
        rail = rail.child(
            div()
                .id("add-bookmark")
                .size(px(36.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .text_xl()
                .child("+")
                .on_click(cx.listener(|this, _, window, cx| this.add_bookmark(window, cx))),
        );

        let connected = self.status.as_ref().is_some_and(|s| s.phase == "connected");
        let snapshot = self.status.as_ref().and_then(|s| s.snapshot.as_ref());
        let active_id = self
            .status
            .as_ref()
            .map_or("", Status::channel_id)
            .to_owned();
        let title = snapshot
            .and_then(|snapshot| {
                snapshot
                    .channels
                    .iter()
                    .find(|channel| channel.id == active_id)
            })
            .map_or("Ycall", |channel| channel.name.as_str())
            .to_owned();
        let mut sidebar = panel()
            .w(relative(0.22))
            .flex_none()
            .flex()
            .flex_col()
            .p_2()
            .gap_2();
        if connected {
            sidebar = sidebar.child(
                div()
                    .id("disconnect")
                    .p_2()
                    .cursor_pointer()
                    .rounded_md()
                    .bg(rgb(0x30343a))
                    .child("断开服务器")
                    .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
            );
            if let Some(snapshot) = snapshot {
                for (kind, label) in [
                    (ChannelKind::Text, "文字频道"),
                    (ChannelKind::Voice, "语音频道"),
                ] {
                    sidebar = sidebar.child(
                        div()
                            .px_2()
                            .text_sm()
                            .text_color(rgb(0xa5adb9))
                            .child(label),
                    );
                    for channel in snapshot
                        .channels
                        .iter()
                        .filter(|channel| channel.kind == kind)
                    {
                        let id = channel.id.clone();
                        let join = id.clone();
                        sidebar = sidebar.child(
                            div()
                                .id(SharedString::from(id.clone()))
                                .p_2()
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(0x34383f)))
                                .rounded_md()
                                .when(active_id == id, |row| row.bg(rgb(0x34383f)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(Err(err)) = this.connection.as_ref().map(|conn| {
                                        conn.send(Command::Join {
                                            channel: join.clone(),
                                            password: String::new(),
                                        })
                                    }) {
                                        this.notice = err;
                                        cx.notify();
                                    }
                                }))
                                .child(channel.name.clone()),
                        );
                        for member in snapshot
                            .members
                            .iter()
                            .filter(|member| member.channel == id)
                        {
                            sidebar = sidebar
                                .child(div().pl_6().text_sm().child(member.nickname.clone()));
                        }
                    }
                }
            }
        }

        let mut main = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                panel()
                    .h(px(48.))
                    .flex()
                    .items_center()
                    .px_4()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            );
        let mut content = panel()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .p_4()
            .text_color(rgb(0xb2bac6));
        if let Some(fields) = &self.bookmark_draft {
            let labels = [
                "书签名称",
                "服务器地址",
                "昵称",
                "服务器密码",
                "默认频道",
                "默认频道密码",
            ];
            let mut form = div()
                .max_w(px(420.))
                .flex()
                .flex_col()
                .gap_2()
                .child("添加书签");
            for (index, (state, label)) in fields.iter().zip(labels).enumerate() {
                form = form
                    .child(div().child(label))
                    .child(if matches!(index, 3 | 5) {
                        Input::new(state).mask_toggle()
                    } else {
                        Input::new(state)
                    });
            }
            content = content.child(
                form.child(
                    div()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .id("cancel-bookmark")
                                .p_2()
                                .cursor_pointer()
                                .child("取消")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.bookmark_draft = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id("save-bookmark")
                                .p_2()
                                .bg(rgb(0x005deb))
                                .rounded_md()
                                .cursor_pointer()
                                .child("确认")
                                .on_click(cx.listener(|this, _, _, cx| this.save_bookmark(cx))),
                        ),
                ),
            );
        } else if connected && !active_id.is_empty() {
            if self
                .channel_draft
                .as_ref()
                .is_some_and(|(channel, _)| channel != &active_id)
            {
                self.channel_draft = None;
            }
            content = content.child(self.channel_chat(&active_id, window, cx));
        }
        main = main.child(if self.notice.is_empty() {
            content
        } else {
            content.child(self.notice.clone())
        });
        let mut root = div()
            .size_full()
            .flex()
            .gap_2()
            .p_2()
            .bg(rgb(0x17181a))
            .text_color(rgb(0xe6eaef))
            .child(rail);
        if connected {
            root = root.child(sidebar);
        }
        root.child(main)
    }
}

fn main() {
    let directory = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join("Ycall/Desktop"))
        })
        .unwrap_or_else(|| PathBuf::from(".ycall"));
    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        if let Err(error) = gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
            cx.new(|_| Desktop::new(directory))
        }) {
            eprintln!("无法打开 Ycall 窗口：{error}");
            cx.quit();
        }
    });
}
