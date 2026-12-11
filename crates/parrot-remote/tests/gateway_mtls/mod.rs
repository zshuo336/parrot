// SPDX-License-Identifier: AGPL-3.0-only
//! Rust TLS and Parrot Wire peers used by the external gateway contracts.
use bytes::{Bytes, BytesMut};
use futures::{SinkExt, StreamExt};
use parrot_remote::{
    admin::{decode_sys_event, SysEvent},
    admin_v2::{encode_admin_cmd_v2, AdminCommandV2, AdminReplyV2},
    error::{decode_err_payload, ErrCode},
    frame::{frame_type, Frame},
    handshake::{HandshakeAckBody, HandshakeBody, TopologyRole},
    tls::{self, TlsConfig},
    transport::FrameCodec,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{client, server};
use tokio_util::codec::Framed;
pub type Error = Box<dyn std::error::Error>;
pub type Client = Framed<client::TlsStream<TcpStream>, FrameCodec>;
pub type Server = Framed<server::TlsStream<TcpStream>, FrameCodec>;

pub fn hello(name: &str, role: TopologyRole) -> Bytes {
    let mut body = BytesMut::new();
    HandshakeBody {
        node_id: name.into(),
        topology_role: role,
        capabilities: parrot_remote::handshake::caps::BIN
            | parrot_remote::handshake::caps::TELL_COMPLETION,
        ..Default::default()
    }
    .encode_tlv(&mut body)
    .unwrap();
    body.freeze()
}

pub async fn connect(
    gateway: &'static str,
    port: u16,
    creds: &TlsConfig,
    name: &str,
    role: TopologyRole,
) -> Result<Client, Error> {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
    let tls = tls::client_connector(creds)?
        .connect(gateway.try_into()?, tcp)
        .await?;
    tls::verify_node_identity(tls.get_ref().1.peer_certificates().unwrap(), gateway)?;
    let mut io = Framed::new(tls, FrameCodec);
    io.send(Frame::handshake(hello(name, role))).await?;
    let ack = io.next().await.ok_or("closed before ACK")??;
    assert_eq!(ack.header.frame_type, frame_type::HANDSHAKE_ACK);
    assert_eq!(HandshakeAckBody::decode_tlv(&ack.payload)?.node_id, gateway);
    Ok(io)
}

pub async fn accept(
    gateway: &str,
    listener: &TcpListener,
    creds: &TlsConfig,
) -> Result<Server, Error> {
    let (tcp, _) = listener.accept().await?;
    let stream = tls::server_acceptor(creds)?.accept(tcp).await?;
    tls::verify_node_identity(stream.get_ref().1.peer_certificates().unwrap(), gateway)?;
    let mut peer = Framed::new(stream, FrameCodec);
    let request = peer.next().await.ok_or("closed before HELLO")??;
    assert_eq!(request.header.frame_type, frame_type::HANDSHAKE);
    assert_eq!(
        HandshakeBody::decode_tlv(&request.payload)?.node_id,
        gateway
    );
    Ok(peer)
}

pub fn forbidden(reply: Frame, cid: u64) {
    assert_eq!(
        (reply.header.frame_type, reply.header.correlation_id),
        (frame_type::REPLY_ERR, cid)
    );
    assert_eq!(
        decode_err_payload(&reply.payload).unwrap().0,
        ErrCode::Forbidden
    );
}

pub async fn admin(io: &mut Client, command: AdminCommandV2) -> AdminReplyV2 {
    let cid = command.req_id();
    let mut f = Frame::handshake(encode_admin_cmd_v2(&command));
    f.header.frame_type = frame_type::SYSTEM_EVENT;
    f.header.correlation_id = cid;
    f.path = "/_admin".into();
    io.send(f).await.unwrap();
    let reply = io.next().await.unwrap().unwrap();
    assert_eq!(
        (reply.header.frame_type, reply.header.correlation_id),
        (frame_type::SYSTEM_EVENT, cid)
    );
    let SysEvent::AdminReplyV2(out) = decode_sys_event(&reply.payload).unwrap() else {
        panic!("expected admin-v2")
    };
    assert_eq!(out.req_id(), cid);
    out
}
