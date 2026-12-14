use protocol::{
    capabilities::{Capabilities, SessionCapabilities},
    desktop::{Channel, Message},
    devices::Platform,
    secure,
};
use std::{
    net::{TcpListener, TcpStream},
    thread,
};

fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    (client, listener.accept().unwrap().0)
}

#[test]
fn authenticated_endpoints_negotiate_view_only_without_clipboard() {
    let (client, server) = pair();
    let mut host = Capabilities::host(Platform::Linux);
    host.receive_input = false;
    host.clipboard = false;
    let expected = host.clone();
    let server = thread::spawn(move || {
        let (mut channel, peer, index) =
            Channel::accept(server, &[[8; 32], [4; 32]], "linux-host", &host).unwrap();
        assert_eq!(index, 1);
        assert_eq!(peer, "mac-controller");
        assert_eq!(
            channel.negotiated,
            SessionCapabilities {
                screen: true,
                input: false,
                clipboard: false,
                text_input: false,
                local_cursor: false,
            }
        );
        channel.writer.send(&Message::Heartbeat).unwrap();
    });
    let (mut channel, id) = Channel::connect_with_capabilities(
        client,
        &[4; 32],
        "mac-controller",
        &Capabilities::controller(Platform::Macos),
    )
    .unwrap();
    assert_eq!(id, "linux-host");
    assert_eq!(channel.peer_capabilities, Some(expected));
    assert!(!channel.negotiated.input && !channel.negotiated.clipboard);
    assert_eq!(channel.reader.recv().unwrap(), Message::Heartbeat);
    server.join().unwrap();
}

#[test]
fn new_controller_connects_to_old_host_without_sending_extra_records() {
    let (client, server) = pair();
    let server = thread::spawn(move || {
        let (mut channel, _) = Channel::connect(server, &[1; 32], "old-host", false).unwrap();
        assert_eq!(channel.reader.recv().unwrap(), Message::Ping(99));
        channel.writer.send(&Message::Pong(99)).unwrap();
    });
    let (mut channel, _) = Channel::connect_with_capabilities(
        client,
        &[1; 32],
        "new-controller",
        &Capabilities::controller(Platform::Macos),
    )
    .unwrap();
    assert_eq!(channel.peer_capabilities, None);
    assert!(!channel.negotiated.local_cursor);
    channel.writer.send(&Message::Ping(99)).unwrap();
    assert_eq!(channel.reader.recv().unwrap(), Message::Pong(99));
    server.join().unwrap();
}

#[test]
fn old_controller_connects_to_new_host_using_a_dedicated_key() {
    let (client, server) = pair();
    let server = thread::spawn(move || {
        let (mut channel, _, index) = Channel::accept(
            server,
            &[[2; 32], [3; 32]],
            "new-host",
            &Capabilities::host(Platform::Windows),
        )
        .unwrap();
        assert_eq!(index, 1);
        assert!(channel.peer_capabilities.is_none());
        assert_eq!(channel.reader.recv().unwrap(), Message::Ping(1));
        channel.writer.send(&Message::Pong(1)).unwrap();
    });
    let (mut channel, _) = Channel::connect(client, &[3; 32], "old-controller", true).unwrap();
    channel.writer.send(&Message::Ping(1)).unwrap();
    assert_eq!(channel.reader.recv().unwrap(), Message::Pong(1));
    server.join().unwrap();
}

#[test]
fn unsupported_codec_disables_the_desktop_and_unknown_capability_bits_are_ignored() {
    let controller = Capabilities::controller(Platform::Macos);
    let mut host = Capabilities::host(Platform::Windows);
    host.encode_h264 = false;
    assert_eq!(
        SessionCapabilities::negotiate(&controller, &host),
        SessionCapabilities {
            screen: false,
            input: false,
            clipboard: false,
            text_input: false,
            local_cursor: false,
        }
    );
    let mut encoded = controller.encode();
    encoded[2] = 0xfe;
    assert_eq!(Capabilities::decode(&encoded).unwrap(), controller);
    assert!(Capabilities::decode(&[2, 0, 0, 0]).is_err());
    assert!(Message::decode(&[14, 1]).is_err());
}

#[test]
fn local_cursor_requires_two_updated_endpoints_and_input() {
    use protocol::desktop::Cursor;
    let mut mac = Capabilities::controller(Platform::Macos);
    let mut pc = Capabilities::host(Platform::Windows);
    pc.local_cursor = true;
    assert!(!SessionCapabilities::negotiate(&mac, &pc).local_cursor);
    let before = mac.encode();
    mac.local_cursor = true;
    assert_eq!(mac.encode(), [1, 1, 0x01, before[3]]);
    assert_eq!(protocol::desktop::VERSION, 2);
    pc.local_cursor = false;
    assert!(!SessionCapabilities::negotiate(&mac, &pc).local_cursor);
    pc.local_cursor = true;
    mac.send_input = false;
    assert!(!SessionCapabilities::negotiate(&mac, &pc).local_cursor);
    mac.send_input = true;
    let (client, server) = pair();
    let host = thread::spawn(move || {
        let (mut channel, _, _) = Channel::accept(server, &[[1; 32]], "pc", &pc).unwrap();
        assert!(channel.negotiated.local_cursor);
        channel.writer.send(&Message::Cursor(Cursor::Text)).unwrap();
    });
    let (mut channel, _) =
        Channel::connect_with_capabilities(client, &[1; 32], "mac", &mac).unwrap();
    assert!(channel.negotiated.local_cursor);
    assert_eq!(
        channel.reader.recv().unwrap(),
        Message::Cursor(Cursor::Text)
    );
    host.join().unwrap();
    for (kind, cursor) in [
        Cursor::Embedded,
        Cursor::Arrow,
        Cursor::Text,
        Cursor::Hand,
        Cursor::Crosshair,
        Cursor::Horizontal,
        Cursor::Vertical,
    ]
    .into_iter()
    .enumerate()
    {
        let wire = [16, kind as u8];
        let msg = Message::decode(&wire).unwrap();
        assert_eq!(msg, Message::Cursor(cursor));
        assert_eq!(msg.encode().unwrap(), wire);
    }
    for invalid in [&[16][..], &[16, 7], &[16, 0, 0]] {
        assert!(Message::decode(invalid).is_err());
    }
}

#[test]
fn keyring_limit_is_checked_before_reading_network_data() {
    let mut io = std::io::Cursor::new(Vec::<u8>::new());
    assert_eq!(
        secure::handshake_responder_many(&mut io, &vec![[0; 32]; 34], 0)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
}
