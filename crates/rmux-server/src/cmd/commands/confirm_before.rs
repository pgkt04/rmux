// Ported from tmux cmd-confirm-before.c @ 8f25579c
use crate::{
    client::ClientFlags,
    cmd::{
        Command, CommandList, arguments,
        queue::{self, CmdReturn},
    },
    ids::{ClientId, QueueItemId},
    server::Server,
    ui::{
        prompt::{PromptFlags, PromptKeyResult, PromptResult, PromptType},
        status::{self, StatusPromptInput},
    },
};
use std::rc::Rc;

struct Confirmation {
    item: Option<QueueItemId>,
    list: Rc<CommandList>,
    key: u8,
    default_yes: bool,
}
impl Confirmation {
    fn finish(&mut self, server: &mut Server, retval: i32) {
        let Some(item) = self.item.take() else {
            return;
        };
        if let Some(c) = server
            .queue
            .items
            .get(item)
            .and_then(|i| i.client)
            .and_then(|c| server.clients.get_mut(c))
            .filter(|c| c.session.is_none())
        {
            c.retval = retval;
        }
        queue::continue_item(&mut server.queue, item);
    }
}
impl StatusPromptInput for Confirmation {
    fn free(&mut self, server: &mut Server) {
        self.finish(server, 1);
    }
    fn fire(
        &mut self,
        server: &mut Server,
        client: ClientId,
        text: Option<&[u8]>,
        _: PromptKeyResult,
    ) -> PromptResult {
        let yes = server
            .clients
            .get(client)
            .is_some_and(|c| !c.flags.contains(ClientFlags::DEAD))
            && text
                .and_then(|s| s.first())
                .is_some_and(|key| *key == self.key || (*key == b'\r' && self.default_yes));
        if yes {
            let state = self
                .item
                .and_then(|item| server.queue.items.get(item).map(|i| i.state));
            if let Ok(batch) = server.queue.get_command(self.list.clone(), state) {
                if let Some(item) = self.item {
                    queue::insert_after(server, item, batch)
                        .expect("live waiting confirmation item");
                } else {
                    queue::append(server, Some(client), batch)
                        .expect("live confirmation client queue");
                }
            }
        }
        self.finish(server, i32::from(!yes));
        PromptResult::Close
    }
}

pub fn execute(server: &mut Server, command: &Command, item: QueueItemId) -> CmdReturn {
    let Some(list) = arguments::make_commands_now(server, command, item, 0, true) else {
        return CmdReturn::Error;
    };
    let key = command.args.get(b'c').unwrap_or(b"y");
    if key.len() != 1 || key[0] <= 31 || key[0] >= 127 {
        queue::error(server, item, b"invalid confirm key");
        return CmdReturn::Error;
    }
    let Some(queued) = server.queue.items.get(item) else {
        return CmdReturn::Error;
    };
    let Some(client) = queued.target_client else {
        return CmdReturn::Normal;
    };
    let target = queued.target;
    let wait = command.args.has(b'b') == 0;
    let mut prompt = if let Some(prompt) = command.args.get(b'p') {
        prompt.to_vec()
    } else {
        let mut prompt = match list.commands.first() {
            Some(first) => {
                let mut prompt = b"Confirm '".to_vec();
                prompt.extend_from_slice(first.entry.name);
                prompt.extend_from_slice(b"'? (");
                prompt
            }
            None => b"Confirm? (".to_vec(),
        };
        prompt.push(key[0]);
        prompt.extend_from_slice(b"/n)");
        prompt
    };
    prompt.push(b' ');
    status::status_prompt_set(
        server,
        client,
        Some(&target),
        &prompt,
        None,
        Box::new(Confirmation {
            item: wait.then_some(item),
            list,
            key: key[0],
            default_yes: command.args.has(b'y') != 0,
        }),
        PromptFlags::SINGLE,
        PromptType::Command,
    );
    if wait {
        CmdReturn::Wait
    } else {
        CmdReturn::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt_for(command: &[u8]) -> String {
        let mut server = Server::new();
        let client = server
            .clients
            .insert(crate::client::Client::new(None, (80, 24)))
            .unwrap();
        let list =
            crate::cmd::parse::CommandParser::parse_from_string(&mut server, command).unwrap();
        let batch = server.queue.get_command(list.clone(), None).unwrap();
        let item = batch.items[0];
        server.queue.items.get_mut(item).unwrap().target_client = Some(client);
        assert_eq!(
            execute(&mut server, &list.commands[0], item),
            CmdReturn::Wait
        );
        status::status_prompt_redraw(&mut server, client);
        status::status_prompt_native(&mut server, client).unwrap()["prompt"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn default_prompt_without_commands() {
        assert_eq!(prompt_for(b"confirm-before \"\""), "Confirm? (y/n) ");
        assert_eq!(prompt_for(b"confirm-before -c x \"\""), "Confirm? (x/n) ");
        assert_eq!(
            prompt_for(b"confirm-before display-message"),
            "Confirm 'display-message'? (y/n) "
        );
    }

    #[test]
    fn freeing_prompt_fails_sessionless_client() {
        let mut server = Server::default();
        let client = server
            .clients
            .insert(crate::client::Client::new(None, (0, 0)))
            .unwrap();
        let batch = server
            .queue
            .get_callback("confirm-test", Box::new(|_, _| CmdReturn::Normal))
            .unwrap();
        let item = batch.items[0];
        server.queue.items.get_mut(item).unwrap().client = Some(client);
        let mut confirm = Confirmation {
            item: Some(item),
            list: Rc::new(CommandList {
                group: 0,
                commands: Vec::new(),
            }),
            key: b'y',
            default_yes: false,
        };
        confirm.free(&mut server);
        assert_eq!(server.clients.get(client).unwrap().retval, 1);
        assert!(confirm.item.is_none());
    }
}
