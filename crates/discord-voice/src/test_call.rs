//! A two-person call against a scripted voice server on loopback; no Discord, no audio device.
use super::test_stream::{TestSocket, event, message};
use super::*;
use crate::test_mls::Delivery;
use client_core::voice::Secret;
use model::Id;
use tokio::net::TcpListener;

/// Short enough to wait out, long enough for the scripted server on a busy PC.
const PATIENCE: Duration = Duration::from_secs(2);
const FRIEND: u64 = 2;
const STUCK: &str = "The call could not be secured with the others in it; rejoin the call";

struct Call {
	listener: TcpListener,
	ws: TestSocket,
	udp: UdpSocket,
	client: SocketAddr,
	delivery: Delivery,
	/// What the client sent while the script waited for something else.
	inbox: VecDeque<Message>,
	texts: Vec<Value>,
	status: tokio::sync::mpsc::UnboundedReceiver<Status>,
	capture: SyncSender<Frame>,
	task: Option<tokio::task::JoinHandle<Result<(), &'static str>>>,
	_controls: watch::Sender<Controls>,
	_playback: Receiver<Frame>,
}

impl Call {
	/// Joined with a transport key and the friend announced, but no group yet. Returns the key
	/// package the client sent.
	async fn join(external_sender: bool) -> (Self, Vec<u8>) {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!("ws://{}", listener.local_addr().unwrap());
		let (capture, capture_rx) = std::sync::mpsc::sync_channel(8);
		let (playback, playback_rx) = std::sync::mpsc::sync_channel(8);
		let (controls, controls_rx) = watch::channel(Controls::default());
		let (status_tx, status) = tokio::sync::mpsc::unbounded_channel();
		let credentials = VoiceConnection {
			channel: Id(3),
			user: Id(1),
			peer: Some(Id(FRIEND)),
			guild: None,
			session: Secret::new("synthetic-session".into()).unwrap(),
			token: Secret::new("synthetic-token".into()).unwrap(),
			endpoint: "not-used-in-test".into(),
			request: 1,
		};
		let task = tokio::spawn(run_inner(
			credentials,
			capture_rx,
			playback,
			controls_rx,
			None,
			None,
			None,
			move |status| status_tx.send(status).map_err(|_| ()),
			Identity::generate(),
			url,
			Some(PATIENCE),
		));
		let (tcp, _) = listener.accept().await.unwrap();
		let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
		message(&mut ws).await;
		let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let port = udp.local_addr().unwrap().port();
		event(&mut ws, json!({"op":8,"d":{"heartbeat_interval":5000}})).await;
		event(
			&mut ws,
			json!({"op":2,"d":{"ssrc":42,"ip":"127.0.0.1","port":port,"modes":[MODE]}}),
		)
		.await;
		let mut probe = [0; 74];
		let (_, client) = udp.recv_from(&mut probe).await.unwrap();
		probe[..4].copy_from_slice(&[0, 2, 0, 70]);
		probe[8..17].copy_from_slice(b"127.0.0.1");
		probe[72..].copy_from_slice(&client.port().to_be_bytes());
		udp.send_to(&probe, client).await.unwrap();
		let mut call = Self {
			listener,
			ws,
			udp,
			client,
			delivery: Delivery::new(),
			inbox: VecDeque::new(),
			texts: Vec::new(),
			status,
			capture,
			task: Some(task),
			_controls: controls,
			_playback: playback_rx,
		};
		assert_eq!(call.text(1).await["d"]["protocol"], "udp");
		if external_sender {
			call.external_sender().await;
		}
		call.send(
			json!({"op":4,"d":{"mode":MODE,"secret_key":vec![7;32],"dave_protocol_version":1}}),
		)
		.await;
		call.arrives().await;
		let package = call.binary(26).await;
		(call, package)
	}
	/// In a call with the friend, who added this device.
	async fn secured() -> (Self, Dave) {
		let (mut call, package) = Self::join(true).await;
		let mut friend = call.friend();
		call.welcomed(&mut friend, &package).await;
		(call, friend)
	}
	/// A fresh client of the friend's, as after a restart.
	fn friend(&self) -> Dave {
		let mut friend = Dave::new(FRIEND, Some(1), 3).unwrap();
		friend
			.session
			.set_external_sender(&self.delivery.external)
			.unwrap();
		friend.connect(&[1, FRIEND]).unwrap();
		friend
	}
	async fn send(&mut self, value: Value) {
		event(&mut self.ws, value).await;
	}
	async fn send_binary(&mut self, opcode: u8, transition: Option<u16>, payload: &[u8]) {
		let mut frame = vec![0, 1, opcode];
		frame.extend(transition.into_iter().flat_map(u16::to_be_bytes));
		frame.extend(payload);
		self.ws.send(Message::Binary(frame.into())).await.unwrap();
	}
	async fn external_sender(&mut self) {
		let external = self.delivery.external.clone();
		self.send_binary(25, None, &external).await;
	}
	async fn arrives(&mut self) {
		self.send(json!({"op":11,"d":{"user_ids":["1","2"]}})).await;
	}
	async fn leaves(&mut self) {
		self.send(json!({"op":13,"d":{"user_id":"2"}})).await;
	}
	/// Discord starts the group over, as for a sole member.
	async fn new_epoch(&mut self) {
		self.send(json!({"op":24,"d":{"protocol_version":1,"epoch":1}}))
			.await;
		self.send(json!({"op":21,"d":{"protocol_version":1,"transition_id":0}}))
			.await;
	}
	/// The next binary message of the client, which must be `opcode`.
	async fn binary(&mut self, opcode: u8) -> Vec<u8> {
		loop {
			let next = match self.inbox.pop_front() {
				Some(next) => next,
				None => timeout(PATIENCE * 5, message(&mut self.ws)).await.unwrap(),
			};
			match next {
				Message::Text(text) => self.texts.push(serde_json::from_str(&text).unwrap()),
				Message::Binary(bytes) => {
					assert_eq!(bytes[0], opcode, "after {:?}", self.texts);
					return bytes.to_vec();
				}
				other => panic!("unexpected client frame {other:?}"),
			}
		}
	}
	async fn text(&mut self, op: u64) -> Value {
		loop {
			if let Some(at) = self.texts.iter().position(|text| text["op"] == op) {
				return self.texts.remove(at);
			}
			let next = timeout(PATIENCE * 5, message(&mut self.ws)).await.unwrap();
			self.inbox.push_back(next);
			while let Some(Message::Text(text)) = self.inbox.back() {
				self.texts.push(serde_json::from_str(text).unwrap());
				self.inbox.pop_back();
			}
		}
	}
	/// Serves the socket until the client reports `wanted`.
	async fn until(&mut self, what: &str, wanted: impl Fn(&Status) -> bool) {
		let deadline = Instant::now() + PATIENCE * 5;
		loop {
			tokio::select! {
				biased;
				status = self.status.recv() => match status {
					Some(status) if wanted(&status) => return,
					Some(_) => {}
					None => panic!("the call ended before {what}: {:?}, {:?}", self.ended().await, client_core::journal::recent()),
				},
				next = message(&mut self.ws) => self.inbox.push_back(next),
				() = tokio::time::sleep_until(deadline) => panic!("still not {what}"),
			}
		}
	}
	async fn until_waiting(&mut self) {
		self.until("waiting", |status| matches!(status, Status::WaitingForPeer))
			.await;
	}
	async fn until_ready(&mut self) {
		self.until("secured", |status| matches!(status, Status::Ready { .. }))
			.await;
	}
	async fn ended(&mut self) -> Result<(), &'static str> {
		timeout(PATIENCE * 5, self.task.take().unwrap())
			.await
			.expect("the call goes on")
			.unwrap()
	}
	/// The friend adds this device with `package`, and both hear each other.
	async fn welcomed(&mut self, friend: &mut Dave, package: &[u8]) {
		let (commit, welcome) = self.delivery.add(friend, package);
		let commit = [&[0, 0], commit.as_slice()].concat();
		friend.group_changed(29, &commit).unwrap();
		self.send_binary(30, Some(0), &welcome).await;
		self.until_ready().await;
		self.hears(friend).await;
	}
	/// Discord proposes to add the friend.
	async fn proposes(&mut self, group: &Dave, friend: &mut Dave) {
		let package = friend.key_package().unwrap();
		let proposal = self.delivery.add_proposal(group, &package);
		self.send_binary(27, None, &proposal).await;
	}
	/// This device adds the friend. `group` stands at the epoch this device's group is at.
	async fn adds(&mut self, group: &Dave, friend: &mut Dave) {
		self.proposes(group, friend).await;
		let (commit, welcome) = Delivery::split(&self.binary(28).await);
		self.send_binary(29, Some(9), &commit).await;
		friend
			.group_changed(30, &[&[0, 9], welcome.as_slice()].concat())
			.unwrap();
		assert_eq!(self.text(23).await["d"]["transition_id"], 9);
		self.send(json!({"op":22,"d":{"transition_id":9}})).await;
		friend.execute(9).unwrap();
		self.until_ready().await;
		self.hears(friend).await;
	}
	/// Everything sent so far has been handled.
	async fn settled(&mut self) {
		self.ws
			.send(Message::Ping(b"fence".to_vec().into()))
			.await
			.unwrap();
		loop {
			match message(&mut self.ws).await {
				Message::Pong(_) => return,
				other => self.inbox.push_back(other),
			}
		}
	}
	/// The voice server crashes and the client resumes on a new socket.
	async fn resumes(&mut self) {
		let crash = tokio_tungstenite::tungstenite::protocol::CloseFrame {
			code: 4015.into(),
			reason: "synthetic server restart".into(),
		};
		self.ws.send(Message::Close(Some(crash))).await.unwrap();
		let (tcp, _) = self.listener.accept().await.unwrap();
		self.ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
		assert_eq!(self.text(7).await["d"]["session_id"], "synthetic-session");
		self.send(json!({"op":8,"d":{"heartbeat_interval":5000}}))
			.await;
		self.send(json!({"op":9,"d":null})).await;
	}
	/// A packet of the friend's voice, made for a group without this device.
	async fn somebody_talks(&self, transport: &mut Encryption, sequence: u8) {
		let header = [0x80, 120, 0, sequence, 0, 0, 0, sequence, 0, 0, 0, 43];
		let packet = transport.seal(&header, b"not for this device").unwrap();
		self.udp.send_to(&packet, self.client).await.unwrap();
	}
	fn speak(&self) {
		while self.capture.try_send([0.25; 960]).is_ok() {}
	}
	/// The audio payload of the client's next packet, if one comes in time.
	async fn audio(&self, within: Duration) -> Option<Vec<u8>> {
		let transport = Encryption::new(&[7; 32]);
		let mut packet = [0; MAX_PACKET];
		timeout(within, async {
			loop {
				let (length, _) = self.udp.recv_from(&mut packet).await.unwrap();
				if let Some(rtp) = transport.open(&packet[..length]) {
					return rtp.payload;
				}
			}
		})
		.await
		.ok()
	}
	async fn hears(&self, friend: &mut Dave) {
		for _ in 0..200 {
			self.speak();
			if let Some(payload) = self.audio(Duration::from_millis(50)).await
				&& let Ok(opus) = friend.session.decrypt(1, davey::MediaType::AUDIO, &payload)
				&& opus != davey::OPUS_SILENCE_PACKET
			{
				return;
			}
		}
		panic!("the friend never heard this device");
	}
	/// Not a packet of media leaves, however much is said.
	async fn sends_nothing(&self) {
		let mut packet = [0; MAX_PACKET];
		while self.udp.try_recv_from(&mut packet).is_ok() {}
		for _ in 0..5 {
			self.speak();
			assert_eq!(self.audio(Duration::from_millis(50)).await, None);
		}
	}
}

/// December 23, 2026: a fresh group, "1 others announced", nothing from the friend. The call
/// failed as "not secured in time" though nobody was there to be secured with.
#[tokio::test]
async fn a_friend_who_is_announced_but_gone_does_not_end_the_call() {
	let (mut call, _gone) = Call::secured().await;
	call.new_epoch().await;
	call.binary(26).await;
	call.until_waiting().await;
	// The package may have been lost: another one, once.
	call.binary(26).await;
	call.sends_nothing().await;
	// Hours later the friend's client is back.
	let mut friend = call.friend();
	let group = call.friend();
	call.adds(&group, &mut friend).await;
}

#[tokio::test]
async fn a_friend_who_comes_back_without_a_key_package_is_waited_for() {
	let (mut call, _gone) = Call::secured().await;
	call.leaves().await;
	call.until_waiting().await;
	call.new_epoch().await;
	call.binary(26).await;
	call.arrives().await;
	call.until("securing", |status| matches!(status, Status::Securing))
		.await;
	call.until_waiting().await;
	let package = call.binary(26).await;
	call.sends_nothing().await;
	let mut friend = call.friend();
	call.welcomed(&mut friend, &package).await;
}

#[tokio::test]
async fn joining_a_friend_who_is_not_there_waits_and_either_key_package_works() {
	let (mut call, first) = Call::join(true).await;
	call.until_waiting().await;
	call.binary(26).await;
	call.sends_nothing().await;
	// The friend's commit was already on its way for the package sent first.
	let mut friend = call.friend();
	call.welcomed(&mut friend, &first).await;
}

/// The friend's client was killed and is back before Discord took the old one out of the group.
#[tokio::test]
async fn a_restarted_friend_is_replaced_within_the_same_group() {
	let (mut call, old) = Call::secured().await;
	call.leaves().await;
	call.until_waiting().await;
	call.arrives().await;
	let remove = call.delivery.remove_proposal(&old, FRIEND);
	call.send_binary(27, None, &remove).await;
	call.binary(28).await; // Superseded: Discord takes the one with both proposals.
	call.sends_nothing().await;
	let mut friend = call.friend();
	call.adds(&old, &mut friend).await;
}

/// Discord may count on a new group without saying so.
#[tokio::test]
async fn a_friend_back_in_a_group_nobody_announced_is_secured() {
	let (mut call, _gone) = Call::secured().await;
	call.leaves().await;
	call.until_waiting().await;
	call.arrives().await;
	let mut friend = call.friend();
	let group = call.friend();
	call.adds(&group, &mut friend).await;
}

#[tokio::test]
async fn an_unanswered_commit_is_retried_once_and_then_ends_the_call_plainly() {
	let (mut call, _) = Call::join(true).await;
	let mut friend = call.friend();
	let group = call.friend();
	call.proposes(&group, &mut friend).await;
	call.binary(28).await;
	// No answer: the client starts over with a new key package.
	call.binary(26).await;
	call.proposes(&group, &mut friend).await;
	call.binary(28).await;
	let ended = loop {
		tokio::select! {
			biased;
			ended = call.task.as_mut().unwrap() => break ended.unwrap(),
			_ = message(&mut call.ws) => {}
		}
	};
	assert_eq!(ended, Err(STUCK));
}

/// Its welcome got lost, so this device asks to be added again.
#[tokio::test]
async fn a_commit_without_its_welcome_is_reported_and_answered_again() {
	let (mut call, package) = Call::join(true).await;
	let mut friend = call.friend();
	let (commit, _lost) = call.delivery.add(&mut friend, &package);
	call.send_binary(29, Some(4), &commit).await;
	friend
		.group_changed(29, &[&[0, 0], commit.as_slice()].concat())
		.unwrap();
	let package = call.binary(26).await;
	assert_eq!(call.text(31).await["d"]["transition_id"], 4);
	let remove = call.delivery.remove_proposal(&friend, 1);
	friend.proposals(&remove).unwrap();
	call.welcomed(&mut friend, &package).await;
}

/// Somebody who is heard is there: the call must not pretend to wait for them.
#[tokio::test]
async fn a_friend_who_talks_in_a_group_without_this_device_is_not_called_absent() {
	let (mut call, _) = Call::join(true).await;
	call.send(json!({"op":5,"d":{"user_id":"2","ssrc":43,"speaking":1}}))
		.await;
	let mut transport = Encryption::new(&[7; 32]);
	let (mut sequence, mut packages) = (0, 0);
	let ended = loop {
		tokio::select! {
			biased;
			ended = call.task.as_mut().unwrap() => break ended.unwrap(),
			status = call.status.recv() => assert!(!matches!(status, Some(Status::WaitingForPeer))),
			next = message(&mut call.ws) => {
				packages += u32::from(matches!(next, Message::Binary(bytes) if bytes[0] == 26));
			}
			() = tokio::time::sleep(Duration::from_millis(100)) => {
				sequence += 1;
				call.somebody_talks(&mut transport, sequence).await;
			}
		}
	};
	assert_eq!((ended, packages), (Err(STUCK), 1));
}

/// Quiet at the moment the time runs out, but heard before it: still there.
#[tokio::test]
async fn a_friend_who_talks_now_and_then_does_not_keep_the_call_securing_forever() {
	let (mut call, _) = Call::join(true).await;
	call.send(json!({"op":5,"d":{"user_id":"2","ssrc":43,"speaking":1}}))
		.await;
	call.until_waiting().await;
	call.binary(26).await;
	let mut transport = Encryption::new(&[7; 32]);
	call.somebody_talks(&mut transport, 1).await;
	call.until("securing", |status| matches!(status, Status::Securing))
		.await;
	call.binary(26).await; // Starting over.
	call.until_waiting().await;
	call.binary(26).await;
	call.somebody_talks(&mut transport, 2).await;
	assert_eq!(call.ended().await, Err(STUCK));
}

/// Discord takes the friend out of the group before it says that they left, or never says it.
#[tokio::test]
async fn nothing_is_sent_for_a_friend_who_is_out_of_the_group() {
	let (mut call, old) = Call::secured().await;
	let remove = call.delivery.remove_proposal(&old, FRIEND);
	call.send_binary(27, None, &remove).await;
	let (commit, _) = Delivery::split(&call.binary(28).await);
	call.send_binary(29, Some(5), &commit).await;
	assert_eq!(call.text(23).await["d"]["transition_id"], 5);
	call.sends_nothing().await;
	call.send(json!({"op":22,"d":{"transition_id":5}})).await;
	call.settled().await;
	call.sends_nothing().await;
	call.until_waiting().await;
	call.new_epoch().await;
	call.binary(26).await;
	let mut friend = call.friend();
	let group = call.friend();
	call.adds(&group, &mut friend).await;
}

#[tokio::test]
async fn a_missing_external_sender_does_not_end_a_call_the_friend_left() {
	let (mut call, _) = Call::join(false).await;
	call.leaves().await;
	call.until_waiting().await;
	call.external_sender().await;
	call.arrives().await;
	let mut friend = call.friend();
	let group = call.friend();
	call.adds(&group, &mut friend).await;
	// Said again while in a group, it changes nothing.
	call.external_sender().await;
	call.settled().await;
	call.hears(&mut friend).await;
}

#[tokio::test]
async fn a_resumed_socket_goes_on_waiting_for_an_absent_friend() {
	let (mut call, _gone) = Call::secured().await;
	call.new_epoch().await;
	call.binary(26).await;
	call.until_waiting().await;
	call.binary(26).await;
	call.resumes().await;
	call.until_waiting().await;
	call.sends_nothing().await;
	let mut friend = call.friend();
	let group = call.friend();
	call.adds(&group, &mut friend).await;
}
