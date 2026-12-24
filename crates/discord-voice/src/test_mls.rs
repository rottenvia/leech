//! Synthetic local MLS delivery service; never connects to Discord.
use crate::crypto::Dave;
use openmls::prelude::tls_codec::Serialize as _;
use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_rust_crypto::OpenMlsRustCrypto;

pub struct Delivery {
	signer: SignatureKeyPair,
	pub external: Vec<u8>,
}
impl Delivery {
	pub fn new() -> Self {
		let signer = SignatureKeyPair::new(SignatureScheme::ECDSA_SECP256R1_SHA256).unwrap();
		let external = ExternalSender::new(
			signer.public().to_vec().into(),
			BasicCredential::new(b"local test voice server".to_vec()).into(),
		)
		.tls_serialize_detached()
		.unwrap();
		Self { signer, external }
	}
	pub fn add_proposal(&self, creator: &Dave, key_package: &[u8]) -> Vec<u8> {
		assert_eq!(key_package[0], 26);
		let package = KeyPackageIn::tls_deserialize_exact_bytes(&key_package[1..]).unwrap();
		let provider = OpenMlsRustCrypto::default();
		let package = package
			.validate(provider.crypto(), ProtocolVersion::Mls10)
			.unwrap();
		let group = creator.session.group().unwrap();
		let proposal = ExternalProposal::new_add::<OpenMlsRustCrypto>(
			package,
			group.group_id().clone(),
			group.epoch(),
			&self.signer,
			SenderExtensionIndex::new(0),
		)
		.unwrap()
		.tls_serialize_detached()
		.unwrap();
		let mut payload = vec![0];
		payload.extend(VLBytes::new(proposal).tls_serialize_detached().unwrap());
		payload
	}
	pub fn remove_proposal(&self, creator: &Dave, user: u64) -> Vec<u8> {
		let group = creator.session.group().unwrap();
		let member = group
			.members()
			.find(|member| member.credential.serialized_content() == user.to_be_bytes())
			.unwrap();
		let proposal = ExternalProposal::new_remove::<OpenMlsRustCrypto>(
			member.index,
			group.group_id().clone(),
			group.epoch(),
			&self.signer,
			SenderExtensionIndex::new(0),
		)
		.unwrap()
		.tls_serialize_detached()
		.unwrap();
		let mut payload = vec![0];
		payload.extend(VLBytes::new(proposal).tls_serialize_detached().unwrap());
		payload
	}
	pub fn add(&self, creator: &mut Dave, key_package: &[u8]) -> (Vec<u8>, Vec<u8>) {
		let payload = self.add_proposal(creator, key_package);
		let result = creator.proposals(&payload).unwrap().unwrap();
		Self::split(&result)
	}
	pub fn split(result: &[u8]) -> (Vec<u8>, Vec<u8>) {
		assert_eq!(result[0], 28);
		let (_, welcome) = MlsMessageIn::tls_deserialize_bytes(&result[1..]).unwrap();
		let commit_len = result.len() - 1 - welcome.len();
		(result[1..1 + commit_len].to_vec(), welcome.to_vec())
	}
}
#[test]
fn dave_two_parties_encrypt_decrypt_reject_tampering_and_transition_gate() {
	let server = Delivery::new();
	let mut alice = Dave::new(1, Some(2), 3).unwrap();
	let mut bob = Dave::new(2, Some(1), 3).unwrap();
	alice.session.set_external_sender(&server.external).unwrap();
	bob.session.set_external_sender(&server.external).unwrap();
	let package = bob.key_package().unwrap();
	let (commit, welcome) = server.add(&mut alice, &package);
	let mut committed = vec![0, 5];
	committed.extend(commit);
	let mut welcomed = vec![0, 5];
	welcomed.extend(welcome);
	assert_eq!(alice.group_changed(29, &committed).unwrap(), Some(5));
	assert_eq!(bob.group_changed(30, &welcomed).unwrap(), Some(5));
	assert!(!alice.ready);
	assert!(!bob.ready);
	alice.execute(5).unwrap();
	bob.execute(5).unwrap();
	let encrypted = alice
		.session
		.encrypt_opus(b"synthetic opus bytes")
		.unwrap()
		.into_owned();
	assert_ne!(encrypted, b"synthetic opus bytes");
	let mut corrupt = encrypted.clone();
	corrupt[0] ^= 1;
	assert!(
		bob.session
			.decrypt(1, davey::MediaType::AUDIO, &corrupt)
			.is_err()
	);
	assert_eq!(
		bob.session
			.decrypt(1, davey::MediaType::AUDIO, &encrypted)
			.unwrap(),
		b"synthetic opus bytes"
	);
	assert!(
		bob.session
			.decrypt(1, davey::MediaType::AUDIO, &encrypted)
			.is_err()
	);
	assert_eq!(
		alice.session.voice_privacy_code(),
		bob.session.voice_privacy_code()
	);
	bob.reset("test").unwrap();
	assert!(!bob.ready);
	assert!(bob.session.encrypt_opus(b"private voice").is_err());
}

#[test]
fn welcome_cannot_add_an_unexpected_dm_peer() {
	let server = Delivery::new();
	let mut alice = Dave::new(1, Some(2), 3).unwrap();
	let mut bob = Dave::new(2, Some(99), 3).unwrap();
	alice.session.set_external_sender(&server.external).unwrap();
	bob.session.set_external_sender(&server.external).unwrap();
	let package = bob.key_package().unwrap();
	let (_, welcome) = server.add(&mut alice, &package);
	let mut welcomed = vec![0, 0];
	welcomed.extend(welcome);
	assert!(bob.group_changed(30, &welcomed).is_err());
	bob.execute(0).unwrap();
	assert!(
		!bob.ready,
		"an execute after the refused welcome enables nothing"
	);
}

#[test]
fn guild_three_party_join_remove_and_empty_room_fail_closed() {
	let server = Delivery::new();
	let mut alice = Dave::new(1, None, 3).unwrap();
	let mut bob = Dave::new(2, None, 3).unwrap();
	let mut charlie = Dave::new(4, None, 3).unwrap();
	for member in [&mut alice, &mut bob, &mut charlie] {
		member
			.session
			.set_external_sender(&server.external)
			.unwrap();
		member.enter_sole_member_waiting().unwrap();
		assert!(member.waiting);
		assert!(!member.ready);
		assert!(member.session.encrypt_opus(b"never plaintext").is_err());
		member.connect(&[1, 2, 4]).unwrap();
		assert!(!member.waiting);
		assert!(member.enter_sole_member_waiting().is_err());
	}
	let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	let transition = |bytes: &[u8], id: u16| [id.to_be_bytes().as_slice(), bytes].concat();
	alice.group_changed(29, &transition(&commit, 0)).unwrap();
	bob.group_changed(30, &transition(&welcome, 0)).unwrap();
	let package = charlie.key_package().unwrap();
	let proposal = server.add_proposal(&alice, &package);
	let result = alice.proposals(&proposal).unwrap().unwrap();
	bob.proposals(&proposal).unwrap();
	let (commit, welcome) = Delivery::split(&result);
	alice.group_changed(29, &transition(&commit, 7)).unwrap();
	bob.group_changed(29, &transition(&commit, 7)).unwrap();
	charlie.group_changed(30, &transition(&welcome, 7)).unwrap();
	assert!(alice.ready && bob.ready && !charlie.ready);
	for member in [&mut alice, &mut bob, &mut charlie] {
		member.execute(7).unwrap();
		assert_eq!(member.session.get_user_ids().unwrap().len(), 3);
	}
	assert_eq!(
		alice.session.voice_privacy_code(),
		bob.session.voice_privacy_code()
	);
	assert_eq!(
		alice.session.voice_privacy_code(),
		charlie.session.voice_privacy_code()
	);
	let audio = alice
		.session
		.encrypt_opus(b"three party audio")
		.unwrap()
		.into_owned();
	assert_eq!(
		bob.session
			.decrypt(1, davey::MediaType::AUDIO, &audio)
			.unwrap(),
		b"three party audio"
	);
	assert_eq!(
		charlie
			.session
			.decrypt(1, davey::MediaType::AUDIO, &audio)
			.unwrap(),
		b"three party audio"
	);
	let proposal = server.remove_proposal(&alice, 4);
	alice.disconnect(4).unwrap();
	bob.disconnect(4).unwrap();
	assert!(!alice.ready);
	let result = alice.proposals(&proposal).unwrap().unwrap();
	bob.proposals(&proposal).unwrap();
	let (commit, welcome) = Delivery::split(&result);
	assert!(welcome.is_empty());
	alice.group_changed(29, &transition(&commit, 8)).unwrap();
	bob.group_changed(29, &transition(&commit, 8)).unwrap();
	alice.execute(8).unwrap();
	bob.execute(8).unwrap();
	let audio = alice
		.session
		.encrypt_opus(b"removed user cannot hear")
		.unwrap()
		.into_owned();
	assert!(
		charlie
			.session
			.decrypt(1, davey::MediaType::AUDIO, &audio)
			.is_err()
	);
	assert_eq!(
		bob.session
			.decrypt(1, davey::MediaType::AUDIO, &audio)
			.unwrap(),
		b"removed user cannot hear"
	);
	alice.disconnect(2).unwrap();
	for _ in 0..5 {
		alice.reinitialize("test").unwrap();
	}
	alice.enter_sole_member_waiting().unwrap();
	assert!(alice.waiting);
	assert!(!alice.ready);
	assert!(alice.connect(&(10..74).collect::<Vec<_>>()).is_err());
	assert!(alice.connect(&[0]).is_err());
	assert!(!alice.contains(10));
	let mut dm = Dave::new(1, Some(2), 3).unwrap();
	assert!(dm.connect(&[4]).is_err());
	// The DM peer hanging up leaves this side alone in the call, like Discord.
	assert!(dm.disconnect(2).unwrap());
	assert!(!dm.contains(2));
	assert!(!dm.ready);
	assert!(dm.disconnect(1).is_err());
	assert!(dm.connect(&[2]).unwrap());
	assert!(dm.contains(2));
}

#[test]
fn guild_welcome_requires_announced_members_and_rejects_duplicate_credentials() {
	let server = Delivery::new();
	let mut alice = Dave::new(1, None, 3).unwrap();
	let mut bob = Dave::new(2, None, 3).unwrap();
	for member in [&mut alice, &mut bob] {
		member
			.session
			.set_external_sender(&server.external)
			.unwrap();
	}
	alice.connect(&[2]).unwrap();
	let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	alice
		.group_changed(29, &[&[0, 0], commit.as_slice()].concat())
		.unwrap();
	// The welcome is cryptographically valid but Alice was never announced to Bob.
	assert!(
		bob.group_changed(30, &[&[0, 0], welcome.as_slice()].concat())
			.is_err()
	);
	assert!(!bob.ready);
	let mut duplicate = Dave::new(2, None, 3).unwrap();
	let (commit, _) = server.add(&mut alice, &duplicate.key_package().unwrap());
	assert!(
		alice
			.group_changed(29, &[&[0, 0], commit.as_slice()].concat())
			.is_err()
	);
	assert!(!alice.ready);
}

/// A call member with the server's external sender, everyone announced.
#[cfg(test)]
fn member(server: &Delivery, own: u64, everyone: &[u64]) -> Dave {
	let mut dave = Dave::new(own, None, 3).unwrap();
	dave.session.set_external_sender(&server.external).unwrap();
	dave.connect(everyone).unwrap();
	dave
}
#[cfg(test)]
fn transition(id: u16, bytes: &[u8]) -> Vec<u8> {
	[id.to_be_bytes().as_slice(), bytes].concat()
}

#[test]
fn protocol_and_group_transitions_do_not_clobber_each_other() {
	let server = Delivery::new();
	let mut alice = member(&server, 1, &[1, 2, 4]);
	// Opcode 21 and 22 before any commit or welcome: accepted, and no media before a group.
	alice.prepare_protocol(1);
	assert!(alice.transitioning());
	alice.execute(1).unwrap();
	assert!(!alice.transitioning() && !alice.ready);

	// A protocol transition prepared and executed after the welcome leaves the group's waiting.
	let mut bob = member(&server, 2, &[1, 2, 4]);
	let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	bob.group_changed(30, &transition(5, &welcome)).unwrap();
	bob.prepare_protocol(2);
	bob.execute(2).unwrap();
	assert!(bob.transitioning() && !bob.ready);
	bob.execute(5).unwrap();
	assert!(!bob.transitioning() && bob.ready);
	alice.group_changed(29, &transition(5, &commit)).unwrap();
	alice.execute(5).unwrap();

	// The group executed first: media runs, and the older protocol execute changes nothing.
	let mut charlie = member(&server, 4, &[1, 2, 4]);
	charlie.prepare_protocol(10);
	let proposal = server.add_proposal(&alice, &charlie.key_package().unwrap());
	let (_, welcome) = Delivery::split(&alice.proposals(&proposal).unwrap().unwrap());
	charlie
		.group_changed(30, &transition(11, &welcome))
		.unwrap();
	charlie.execute(11).unwrap();
	assert!(!charlie.transitioning() && charlie.ready);
	charlie.execute(10).unwrap();
	assert!(charlie.ready);
}

#[test]
fn unprepared_and_repeated_executes_are_ignored() {
	let server = Delivery::new();
	let mut alice = member(&server, 1, &[1, 2]);
	let mut bob = member(&server, 2, &[1, 2]);
	alice.execute(99).unwrap();
	assert!(!alice.ready, "nothing prepared, nothing enabled");
	let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	alice.group_changed(29, &transition(5, &commit)).unwrap();
	bob.group_changed(30, &transition(5, &welcome)).unwrap();
	alice.execute(6).unwrap();
	assert!(
		!alice.ready && alice.transitioning(),
		"another id is not this one"
	);
	for _ in 0..2 {
		alice.execute(5).unwrap();
		assert!(alice.ready && !alice.transitioning());
	}

	// Executes still on their way when opcode 31, epoch 1 or an empty room dropped the group.
	bob.reset("test").unwrap();
	bob.execute(5).unwrap();
	assert!(!bob.ready && !bob.waiting);
	alice.prepare_protocol(7);
	alice.reinitialize("test").unwrap();
	alice.execute(7).unwrap();
	assert!(!alice.ready);
	alice.prepare_protocol(8);
	alice.disconnect(2).unwrap();
	alice.enter_sole_member_waiting().unwrap();
	alice.execute(8).unwrap();
	assert!(alice.waiting && !alice.ready, "still waiting for a peer");
	assert!(alice.session.encrypt_opus(b"never plaintext").is_err());
}

#[test]
fn a_second_join_before_the_first_executes_secures_with_the_newest_group() {
	let server = Delivery::new();
	let everyone = [1, 2, 4];
	let mut alice = member(&server, 1, &everyone);
	let mut bob = member(&server, 2, &everyone);
	let mut charlie = member(&server, 4, &everyone);
	let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	alice.group_changed(29, &transition(5, &commit)).unwrap();
	bob.group_changed(30, &transition(5, &welcome)).unwrap();
	let proposal = server.add_proposal(&alice, &charlie.key_package().unwrap());
	let (commit, welcome) = Delivery::split(&alice.proposals(&proposal).unwrap().unwrap());
	bob.proposals(&proposal).unwrap();
	alice.group_changed(29, &transition(6, &commit)).unwrap();
	bob.group_changed(29, &transition(6, &commit)).unwrap();
	charlie.group_changed(30, &transition(6, &welcome)).unwrap();
	// Both ways Discord may finish: every execute in order, or only the newest.
	alice.execute(5).unwrap();
	assert!(!alice.ready, "the keys are already the second group's");
	alice.execute(6).unwrap();
	bob.execute(6).unwrap();
	charlie.execute(6).unwrap();
	assert!(alice.ready && bob.ready && charlie.ready);
	assert!(!alice.transitioning() && !bob.transitioning());
	bob.execute(5).unwrap();
	assert!(
		bob.ready,
		"a late execute of the superseded one changes nothing"
	);
	let audio = alice
		.session
		.encrypt_opus(b"all three")
		.unwrap()
		.into_owned();
	assert_eq!(
		charlie
			.session
			.decrypt(1, davey::MediaType::AUDIO, &audio)
			.unwrap(),
		b"all three"
	);
	// The list of prepared transitions stays bounded, and the newest still executes.
	for id in 100..200 {
		alice.prepare_protocol(id);
	}
	alice.execute(199).unwrap();
	assert!(alice.ready && !alice.transitioning());
}

#[test]
fn a_commit_for_the_others_leaves_a_joining_device_able_to_take_its_welcome() {
	let server = Delivery::new();
	let mut alice = member(&server, 1, &[1, 2]);
	let mut bob = member(&server, 2, &[1, 2]);
	let package = bob.key_package().unwrap();
	let (commit, welcome) = server.add(&mut alice, &package);
	// Bob proposed a group of his own; the server picked Alice's.
	server.add(&mut bob, &alice.key_package().unwrap());
	assert_eq!(bob.group_changed(29, &transition(5, &commit)), Ok(None));
	assert!(!bob.ready && !bob.transitioning());
	assert_eq!(
		bob.group_changed(30, &transition(5, &welcome)),
		Ok(Some(5)),
		"the key package the welcome was made for is still there"
	);
	bob.execute(5).unwrap();
	assert!(bob.ready);
	// In a group, a commit that does not fit is refused, and so reported to Discord.
	assert!(bob.group_changed(29, &transition(6, &commit)).is_err());
}

/// Discord takes one commit of an epoch, whichever arrived first.
#[test]
fn a_replaced_commit_that_discord_took_is_refused_instead_of_merging_the_newer_one() {
	let server = Delivery::new();
	let mut alice = member(&server, 1, &[1, 2, 4]);
	let mut bob = member(&server, 2, &[1, 2, 4]);
	let mut charlie = member(&server, 4, &[1, 2, 4]);
	let (first, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	server.add(&mut alice, &charlie.key_package().unwrap());
	bob.group_changed(30, &transition(5, &welcome)).unwrap();
	bob.execute(5).unwrap();
	assert!(alice.group_changed(29, &transition(5, &first)).is_err());
	assert!(!alice.ready, "its keys would be nobody else's");
}

#[test]
fn both_rejoining_at_once_end_up_in_one_group() {
	let server = Delivery::new();
	// Whoever Discord picks, the other's own commit is dropped for the welcome.
	for alice_wins in [true, false] {
		let mut alice = member(&server, 1, &[1, 2]);
		let mut bob = member(&server, 2, &[1, 2]);
		let packages = (alice.key_package().unwrap(), bob.key_package().unwrap());
		let to_alice = server.add(&mut alice, &packages.1);
		let to_bob = server.add(&mut bob, &packages.0);
		let (winner, loser, (commit, welcome)) = if alice_wins {
			(&mut alice, &mut bob, to_alice)
		} else {
			(&mut bob, &mut alice, to_bob)
		};
		winner.group_changed(29, &transition(5, &commit)).unwrap();
		assert!(!loser.unanswered(), "a commit of its own is under way");
		loser.group_changed(30, &transition(5, &welcome)).unwrap();
		winner.execute(5).unwrap();
		loser.execute(5).unwrap();
		assert!(alice.ready && bob.ready);
		assert_eq!(
			alice.session.voice_privacy_code(),
			bob.session.voice_privacy_code()
		);
	}
}

#[test]
fn a_removal_that_leaves_this_device_alone_keeps_it_waiting() {
	let server = Delivery::new();
	let mut alice = member(&server, 1, &[1, 2]);
	let mut bob = member(&server, 2, &[1, 2]);
	let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	alice.group_changed(29, &transition(5, &commit)).unwrap();
	bob.group_changed(30, &transition(5, &welcome)).unwrap();
	alice.execute(5).unwrap();
	bob.execute(5).unwrap();
	let remove = server.remove_proposal(&bob, 2);
	alice.disconnect(2).unwrap();
	alice.enter_sole_member_waiting().unwrap();
	let (commit, _) = Delivery::split(&alice.proposals(&remove).unwrap().unwrap());
	alice.group_changed(29, &transition(6, &commit)).unwrap();
	alice.execute(6).unwrap();
	assert!(alice.waiting && !alice.ready);
	// Bob is back, and announced long before he asks for anything.
	alice.connect(&[2]).unwrap();
	assert!(alice.unanswered());
	let mut bob = member(&server, 2, &[1, 2]);
	let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	assert!(!alice.unanswered());
	alice.group_changed(29, &transition(7, &commit)).unwrap();
	bob.group_changed(30, &transition(7, &welcome)).unwrap();
	alice.execute(7).unwrap();
	bob.execute(7).unwrap();
	assert!(alice.ready && bob.ready);
}

#[test]
fn a_member_back_on_a_new_device_does_not_share_the_group_of_the_old_one() {
	let server = Delivery::new();
	let everyone = [1, 2, 4]; // 4 is in the call all along, and in no group.
	for new_group in [false, true] {
		let mut alice = member(&server, 1, &everyone);
		let mut bob = member(&server, 2, &everyone);
		let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
		alice.group_changed(29, &transition(0, &commit)).unwrap();
		bob.group_changed(30, &transition(0, &welcome)).unwrap();
		assert!(alice.ready && alice.shared());
		alice.disconnect(2).unwrap();
		alice.connect(&[2]).unwrap();
		alice.prepare_protocol(3);
		alice.execute(3).unwrap();
		assert!(!alice.ready && !alice.shared() && alice.unanswered());

		let mut back = member(&server, 2, &everyone);
		let package = back.key_package().unwrap();
		let added = if new_group {
			// Discord began another group without saying so: join in, do not end the call.
			let fresh = member(&server, 4, &everyone);
			alice.proposals(&server.add_proposal(&fresh, &package))
		} else {
			let add = server.add_proposal(&alice, &package);
			alice.proposals(&server.remove_proposal(&alice, 2)).unwrap();
			alice.proposals(&add)
		};
		let (commit, welcome) = Delivery::split(&added.unwrap().unwrap());
		alice.group_changed(29, &transition(4, &commit)).unwrap();
		back.group_changed(30, &transition(4, &welcome)).unwrap();
		alice.execute(4).unwrap();
		back.execute(4).unwrap();
		assert!(alice.ready && back.ready);
		let audio = alice.session.encrypt_opus(b"back").unwrap().into_owned();
		let heard = back.session.decrypt(1, davey::MediaType::AUDIO, &audio);
		assert_eq!(heard.unwrap(), b"back");
		assert!(
			bob.session
				.decrypt(1, davey::MediaType::AUDIO, &audio)
				.is_err()
		);
	}
}

/// Merging the newest commit when Discord took an old one would give keys nobody else has.
#[test]
fn a_commit_replaced_long_ago_is_refused() {
	let server = Delivery::new();
	let everyone: Vec<u64> = (1..20).collect();
	let mut alice = member(&server, 1, &everyone);
	let mut bob = member(&server, 2, &everyone);
	let (commit, welcome) = server.add(&mut alice, &bob.key_package().unwrap());
	alice.group_changed(29, &transition(0, &commit)).unwrap();
	bob.group_changed(30, &transition(0, &welcome)).unwrap();
	let mut commits = (3..15).map(|user| {
		let package = member(&server, user, &everyone).key_package().unwrap();
		server.add(&mut alice, &package).0
	});
	let first = commits.next().unwrap();
	assert_eq!(commits.count(), 11);
	assert!(alice.group_changed(29, &transition(5, &first)).is_err());
	assert!(!alice.ready);
}
