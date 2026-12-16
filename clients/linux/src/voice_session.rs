//! Push-to-talk to the brain and the agent's voice out, OS-neutral: generic
//! over [`AudioCapture`] and [`AudioPlayback`], driven by the GUI or CLI loop
//! through [`VoiceSession::tick`]. No threads of its own.
//!
//! - The microphone opens on `ptt_down` and closes on `ptt_up`, a cancel, the
//!   cap, an error or `Drop` (no hot mic).
//! - A recording never passes `MAX_TALK_S`: at the cap (by bytes, or by wall
//!   clock if the key-up was lost) the mic closes and `input.audio.end` goes
//!   out, so the brain transcribes the first 120 s instead of dropping it all.
//! - Esc twice, stop or a takeover while talking drop the recording: the mic
//!   closes and no `input.audio.end` is sent. The core sends
//!   `computer.input.nack` for each of them, and the brain's `stop()` clears
//!   its audio buffer on a NACK, so half a sentence is never transcribed or
//!   acted on, nor prepended to the next one. A drop also latches until the
//!   key goes up: key autorepeat cannot restart the recording mid-sentence.
//! - A microphone that fails after audio was sent stops the session (as Esc
//!   twice does) for the same reason: without a NACK the brain would keep the
//!   partial audio.
//! - Agent voice is played only while nobody talks; talking, Esc and stop
//!   silence it at once.

use std::time::{Duration, Instant};

use freefall_client_core::Client;
use freefall_client_core::safety::Decision;
use freefall_client_core::transport::Transport;

use crate::audio::{AudioCapture, AudioPlayback, MAX_TALK_BYTES, MAX_TALK_S};

/// Why `set_live(true)` fails when the brain transcribes on this computer.
pub const LIVE_REFUSED_LOCAL: &str =
    "Live is off: speech-to-text runs on this computer (voice_local). Push to talk still works.";

/// Upper bound of chunks sent in one `tick` (about 4 s of audio), so a
/// flooded capture queue cannot stall the loop.
const MAX_CHUNKS_PER_TICK: usize = 100;

/// What a call did to the recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceEvent {
    /// The microphone is open; the user is talking.
    Listening,
    /// Key up: `bytes` of audio went out, then `input.audio.end`.
    Sent { bytes: usize },
    /// `MAX_TALK_S` reached: mic closed, `input.audio.end` sent. Release the
    /// key to talk again.
    Capped { bytes: usize },
    /// Esc, stop, takeover or a failed mic: mic closed, the recording dropped,
    /// no `input.audio.end`.
    Dropped { bytes: usize },
}

pub struct VoiceSession<C: AudioCapture, P: AudioPlayback> {
    mic: C,
    speaker: Option<P>,
    talking: bool,
    /// After a drop or the cap, until the key goes up.
    needs_release: bool,
    started: Instant,
    sent: usize,
}

impl<C: AudioCapture, P: AudioPlayback> VoiceSession<C, P> {
    /// `speaker` is the opt-in voice out; without one agent voice is discarded.
    pub fn new(mic: C, speaker: Option<P>) -> Self {
        VoiceSession {
            mic,
            speaker,
            talking: false,
            needs_release: false,
            started: Instant::now(),
            sent: 0,
        }
    }

    pub fn mic(&self) -> &C {
        &self.mic
    }

    pub fn speaker(&self) -> Option<&P> {
        self.speaker.as_ref()
    }

    /// True while a recording is open.
    pub fn is_talking(&self) -> bool {
        self.talking
    }

    /// Audio bytes sent for the current (or last) recording.
    pub fn sent_bytes(&self) -> usize {
        self.sent
    }

    /// Talk key down: silence the agent and open the microphone. Refused on
    /// a stopped session. `Ok(None)` for a repeat (autorepeat, still held
    /// after a drop or the cap).
    pub fn ptt_down<T: Transport>(&mut self, client: &mut Client<T>) -> Result<Option<VoiceEvent>, String> {
        if client.stopped() {
            return Err("stopped by the user: start a new session to talk".into());
        }
        if self.talking || self.needs_release {
            return Ok(None);
        }
        self.mute(client);
        self.mic.start()?;
        self.talking = true;
        self.started = Instant::now();
        self.sent = 0;
        Ok(Some(VoiceEvent::Listening))
    }

    /// Talk key up: close the microphone, send what is left and
    /// `input.audio.end`. `Ok(None)` when nothing was recording.
    pub fn ptt_up<T: Transport>(&mut self, client: &mut Client<T>) -> Result<Option<VoiceEvent>, String> {
        self.needs_release = false;
        if !self.talking {
            return Ok(None);
        }
        if client.stopped() {
            return Ok(Some(self.drop_recording()));
        }
        self.finish(client).map(|bytes| Some(VoiceEvent::Sent { bytes }))
    }

    /// Drive the session from the loop: send recorded chunks, enforce the
    /// cap, drop the recording once the session stopped, and play voice out.
    pub fn tick<T: Transport>(&mut self, client: &mut Client<T>) -> Result<Option<VoiceEvent>, String> {
        self.tick_at(client, Instant::now())
    }

    /// `tick` with the caller's clock (tests, loops with their own time).
    pub fn tick_at<T: Transport>(
        &mut self,
        client: &mut Client<T>,
        now: Instant,
    ) -> Result<Option<VoiceEvent>, String> {
        let event = self.pump_mic(client, now)?;
        self.play_voice_out(client)?;
        Ok(event)
    }

    /// The loop saw a user decision from the core (`poll_user`, a batch):
    /// a takeover or Esc twice drops the recording (the core NACKed, so the
    /// brain dropped its part) and silences the agent.
    pub fn on_decision(&mut self, d: Decision) -> Option<VoiceEvent> {
        if d == Decision::Ignore {
            return None;
        }
        self.mute_speaker();
        self.talking.then(|| self.drop_recording())
    }

    /// The stop button or shortcut: drop the recording, silence the agent,
    /// then stop the session (Esc twice). Returns what the core released.
    pub fn stop<T: Transport>(&mut self, client: &mut Client<T>) -> Result<Vec<String>, String> {
        if self.talking {
            self.drop_recording();
        }
        self.mute(client);
        client.stop()
    }

    /// Silence the agent now: queued voice in the core and the speaker (Esc once).
    pub fn mute<T: Transport>(&mut self, client: &mut Client<T>) {
        drop(client.drain_voice_out());
        self.mute_speaker();
    }

    /// Toggle Live. On is refused when the brain transcribes locally
    /// ([`LIVE_REFUSED_LOCAL`]) or the session stopped; `speak` asks for
    /// the agent's voice. Off also silences the agent.
    pub fn set_live<T: Transport>(&mut self, client: &mut Client<T>, on: bool, speak: bool) -> Result<(), String> {
        if on {
            if client.voice_local {
                return Err(LIVE_REFUSED_LOCAL.into());
            }
            return client.start_live(speak);
        }
        self.mute(client);
        if client.live() { client.stop_live() } else { Ok(()) }
    }

    fn pump_mic<T: Transport>(&mut self, client: &mut Client<T>, now: Instant) -> Result<Option<VoiceEvent>, String> {
        if !self.talking {
            return Ok(None);
        }
        if client.stopped() {
            self.mute_speaker();
            return Ok(Some(self.drop_recording()));
        }
        for _ in 0..MAX_CHUNKS_PER_TICK {
            match self.mic.read_chunk(Duration::ZERO) {
                Ok(Some(chunk)) => {
                    if let Err(e) = self.send_chunk(client, &chunk) {
                        self.drop_recording();
                        return Err(e);
                    }
                }
                Ok(None) => break,
                Err(e) => return Err(self.mic_failed(client, e)),
            }
        }
        let timed_out = now.saturating_duration_since(self.started) >= Duration::from_secs(MAX_TALK_S.into());
        if self.mic.capped() || self.sent >= MAX_TALK_BYTES || timed_out {
            let bytes = self.finish(client)?;
            self.needs_release = true;
            return Ok(Some(VoiceEvent::Capped { bytes }));
        }
        Ok(None)
    }

    /// Close the mic, send the rest and `input.audio.end`.
    fn finish<T: Transport>(&mut self, client: &mut Client<T>) -> Result<usize, String> {
        self.talking = false;
        let rest = self.mic.stop();
        for chunk in rest {
            self.send_chunk(client, &chunk)?;
        }
        client.send_audio_end()?;
        Ok(self.sent)
    }

    /// Never more than `MAX_TALK_BYTES` per recording, whatever the backend hands over.
    fn send_chunk<T: Transport>(&mut self, client: &mut Client<T>, chunk: &[u8]) -> Result<(), String> {
        let room = MAX_TALK_BYTES.saturating_sub(self.sent);
        let n = chunk.len().min(room) / 2 * 2;
        if n == 0 {
            return Ok(());
        }
        client.send_audio_chunk(&chunk[..n])?;
        self.sent += n;
        Ok(())
    }

    fn drop_recording(&mut self) -> VoiceEvent {
        self.talking = false;
        self.needs_release = true;
        drop(self.mic.stop());
        VoiceEvent::Dropped { bytes: self.sent }
    }

    /// The mic failed mid-recording: drop it; if audio already went out,
    /// stop the session so the brain discards it (see the module docs).
    fn mic_failed<T: Transport>(&mut self, client: &mut Client<T>, e: String) -> String {
        let sent = self.sent;
        self.drop_recording();
        if sent == 0 {
            return format!("microphone failed: {e}");
        }
        self.mute(client);
        match client.stop() {
            Ok(_) => format!("microphone failed: {e}; Freefall stopped and dropped the recording"),
            Err(stop) => format!("microphone failed: {e}; stopping failed too: {stop}"),
        }
    }

    fn play_voice_out<T: Transport>(&mut self, client: &mut Client<T>) -> Result<(), String> {
        let voice = client.drain_voice_out();
        if self.talking || client.stopped() {
            return Ok(()); // the user talking interrupts the agent
        }
        let Some(speaker) = self.speaker.as_mut() else {
            return Ok(());
        };
        for pcm in voice {
            if let Err(e) = speaker.play(&pcm) {
                speaker.mute_and_drain();
                return Err(format!("voice out failed: {e}"));
            }
        }
        Ok(())
    }

    fn mute_speaker(&mut self) {
        if let Some(s) = self.speaker.as_mut() {
            s.mute_and_drain();
        }
    }
}

impl<C: AudioCapture, P: AudioPlayback> Drop for VoiceSession<C, P> {
    /// The mic never outlives the session.
    fn drop(&mut self) {
        if self.mic.is_open() {
            drop(self.mic.stop());
        }
        self.mute_speaker();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{CHUNK_BYTES, FakeAudio};
    use freefall_client_core::media::{self, MediaKind};
    use freefall_client_core::transport::{Incoming, MemTransport, mem_pair};
    use freefall_client_core::{ClientConfig, fakes};
    use serde_json::{Value, json};

    const T: Duration = Duration::from_millis(200);

    struct Brain(MemTransport);

    impl Brain {
        fn say(&mut self, kind: &str, data: Value) {
            let env = json!({"type": kind, "id": "evt_b", "session": "s_1", "ts": 1.0, "data": data});
            self.0.send_text(env.to_string()).unwrap();
        }
        fn voice(&mut self, pcm: &[u8]) {
            self.0
                .send_binary(media::encode(MediaKind::VoiceOut, 1.0, 1, pcm))
                .unwrap();
        }
        /// Everything the client sent: ("audio", bytes) for audio frames, (type, data) else.
        fn drain(&mut self) -> Vec<(String, Value)> {
            let mut out = Vec::new();
            while let Some(m) = self.0.recv(Duration::from_millis(20)).unwrap() {
                out.push(match m {
                    Incoming::Text(t) => {
                        let v: Value = serde_json::from_str(&t).unwrap();
                        (v["type"].as_str().unwrap().to_string(), v["data"].clone())
                    }
                    Incoming::Binary(b) => {
                        let (kind, _, _, pcm) = media::decode(&b).unwrap();
                        assert_eq!(kind, MediaKind::AudioIn);
                        ("audio".into(), json!(pcm.len()))
                    }
                    Incoming::Closed => panic!("closed"),
                });
            }
            out
        }
        fn audio_bytes(sent: &[(String, Value)]) -> usize {
            sent.iter()
                .filter(|(k, _)| k == "audio")
                .map(|(_, n)| n.as_u64().unwrap() as usize)
                .sum()
        }
        fn kinds(sent: &[(String, Value)]) -> Vec<&str> {
            sent.iter().map(|(k, _)| k.as_str()).filter(|k| *k != "audio").collect()
        }
    }

    fn session(voice_local: bool) -> (Client<MemTransport>, Brain) {
        let (client_end, brain_end) = mem_pair();
        let mut cfg = ClientConfig::new("freefall-test/0.1");
        cfg.live = true;
        cfg.voice_out = true;
        let mut brain = Brain(brain_end);
        brain.say(
            "session.created",
            json!({"session": "s_1", "brain": "freefall/0.2", "voice_local": voice_local}),
        );
        let mut c = Client::new(cfg, client_end, fakes::backends(None).0);
        c.start(T).unwrap();
        assert_eq!(Brain::kinds(&brain.drain()), vec!["session.create"]);
        (c, brain)
    }

    fn voice(input_bytes: usize) -> VoiceSession<FakeAudio, FakeAudio> {
        VoiceSession::new(FakeAudio::new(vec![1; input_bytes]), Some(FakeAudio::default()))
    }

    #[test]
    fn voice_ptt_sends_audio_then_exactly_one_end() {
        let (mut c, mut brain) = session(false);
        let mut v = voice(CHUNK_BYTES * 3 + 100);
        assert!(!v.mic().is_open(), "no mic before the key");
        assert_eq!(v.ptt_down(&mut c).unwrap(), Some(VoiceEvent::Listening));
        assert!(v.mic().is_open());
        assert_eq!(v.ptt_down(&mut c).unwrap(), None, "autorepeat is a no-op");
        assert_eq!(v.mic().starts, 1);
        assert_eq!(v.tick(&mut c).unwrap(), None);
        assert_eq!(v.sent_bytes(), CHUNK_BYTES * 3);
        assert_eq!(
            v.ptt_up(&mut c).unwrap(),
            Some(VoiceEvent::Sent {
                bytes: CHUNK_BYTES * 3 + 100
            })
        );
        assert!(!v.mic().is_open(), "mic closed on key up");
        let sent = brain.drain();
        assert_eq!(Brain::audio_bytes(&sent), CHUNK_BYTES * 3 + 100);
        assert_eq!(Brain::kinds(&sent), vec!["input.audio.end"]);
        assert_eq!(sent.last().unwrap().1, json!({}), "audio end is exactly {{}}");
        assert_eq!(v.ptt_up(&mut c).unwrap(), None, "a second key up sends nothing");
        assert!(brain.drain().is_empty());
    }

    #[test]
    fn voice_cap_ends_the_recording_at_120_s_and_latches() {
        let (mut c, mut brain) = session(false);
        let mut v = voice(MAX_TALK_BYTES + 10 * CHUNK_BYTES);
        v.mic.buffer = 48_000;
        v.ptt_down(&mut c).unwrap();
        let mut event = None;
        for _ in 0..100 {
            event = v.tick(&mut c).unwrap();
            if event.is_some() {
                break;
            }
        }
        assert_eq!(event, Some(VoiceEvent::Capped { bytes: MAX_TALK_BYTES }));
        assert!(!v.mic().is_open(), "the cap closes the mic");
        let sent = brain.drain();
        assert_eq!(Brain::audio_bytes(&sent), MAX_TALK_BYTES, "never past the brain's cap");
        assert_eq!(Brain::kinds(&sent), vec!["input.audio.end"]);
        // Still held: autorepeat does not start a new recording.
        assert_eq!(v.ptt_down(&mut c).unwrap(), None);
        assert_eq!(v.ptt_up(&mut c).unwrap(), None, "already ended");
        assert!(brain.drain().is_empty());
        assert_eq!(v.ptt_down(&mut c).unwrap(), Some(VoiceEvent::Listening));
    }

    #[test]
    fn voice_wall_clock_cap_closes_a_mic_whose_key_up_was_lost() {
        let (mut c, mut brain) = session(false);
        let mut v = voice(CHUNK_BYTES);
        v.ptt_down(&mut c).unwrap();
        assert_eq!(v.tick(&mut c).unwrap(), None);
        let later = Instant::now() + Duration::from_secs(MAX_TALK_S.into());
        assert_eq!(
            v.tick_at(&mut c, later).unwrap(),
            Some(VoiceEvent::Capped { bytes: CHUNK_BYTES })
        );
        assert!(!v.mic().is_open());
        assert_eq!(Brain::kinds(&brain.drain()), vec!["input.audio.end"]);
    }

    #[test]
    fn voice_stop_while_talking_drops_without_audio_end() {
        let (mut c, mut brain) = session(false);
        let mut v = voice(CHUNK_BYTES * 2);
        v.ptt_down(&mut c).unwrap();
        v.tick(&mut c).unwrap();
        v.stop(&mut c).unwrap();
        assert!(!v.mic().is_open() && !v.is_talking());
        assert!(c.stopped());
        let sent = brain.drain();
        assert_eq!(Brain::kinds(&sent), vec!["computer.input.nack"], "a NACK, no audio end");
        assert_eq!(v.ptt_up(&mut c).unwrap(), None);
        assert!(brain.drain().is_empty());
        assert!(v.ptt_down(&mut c).is_err(), "refused once stopped");
        assert_eq!(v.mic().starts, 1, "the mic did not open again");
    }

    #[test]
    fn voice_esc_twice_seen_by_the_core_drops_on_the_next_tick() {
        let (mut c, mut brain) = session(false);
        let mut v = voice(CHUNK_BYTES * 2);
        v.ptt_down(&mut c).unwrap();
        c.stop().unwrap(); // as the core does for Esc twice
        assert_eq!(v.tick(&mut c).unwrap(), Some(VoiceEvent::Dropped { bytes: 0 }));
        assert!(!v.mic().is_open());
        assert!(v.speaker().unwrap().drains >= 1, "the agent is silenced");
        let sent = brain.drain();
        assert_eq!(Brain::audio_bytes(&sent), 0);
        assert!(!Brain::kinds(&sent).contains(&"input.audio.end"));
    }

    #[test]
    fn voice_takeover_drops_and_latches_until_key_up() {
        let (mut c, mut brain) = session(false);
        let mut v = voice(CHUNK_BYTES * 2);
        assert_eq!(v.on_decision(Decision::Interrupt), None, "not talking");
        v.ptt_down(&mut c).unwrap();
        v.tick(&mut c).unwrap();
        assert_eq!(v.on_decision(Decision::Ignore), None);
        assert_eq!(
            v.on_decision(Decision::Interrupt),
            Some(VoiceEvent::Dropped { bytes: CHUNK_BYTES * 2 })
        );
        assert!(!v.mic().is_open());
        assert_eq!(v.ptt_down(&mut c).unwrap(), None, "still held: no new recording");
        assert_eq!(v.ptt_up(&mut c).unwrap(), None, "no audio end for a dropped recording");
        assert!(!Brain::kinds(&brain.drain()).contains(&"input.audio.end"));
        assert_eq!(v.ptt_down(&mut c).unwrap(), Some(VoiceEvent::Listening));
    }

    #[test]
    fn voice_mic_that_fails_to_open_sends_nothing() {
        let (mut c, mut brain) = session(false);
        let mut v = voice(0);
        v.mic.fail_start = Some("no mic".into());
        assert_eq!(v.ptt_down(&mut c).unwrap_err(), "no mic");
        assert!(!v.is_talking() && !v.mic().is_open());
        assert!(brain.drain().is_empty());
        assert!(!c.stopped());
    }

    #[test]
    fn voice_out_plays_when_quiet_and_is_cut_by_talking() {
        let (mut c, mut brain) = session(false);
        let mut v = voice(CHUNK_BYTES);
        brain.voice(&[7; 8]);
        c.pump(T).unwrap();
        v.tick(&mut c).unwrap();
        assert_eq!(v.speaker().unwrap().played, vec![7; 8]);

        // Talking silences what plays and discards what arrives meanwhile.
        v.ptt_down(&mut c).unwrap();
        assert!(v.speaker().unwrap().played.is_empty());
        brain.voice(&[8; 4]);
        c.pump(T).unwrap();
        v.tick(&mut c).unwrap();
        assert!(v.speaker().unwrap().played.is_empty());
        v.ptt_up(&mut c).unwrap();
        v.tick(&mut c).unwrap();
        assert!(v.speaker().unwrap().played.is_empty(), "nothing stale plays after");

        brain.voice(&[9; 2]);
        c.pump(T).unwrap();
        v.mute(&mut c);
        v.tick(&mut c).unwrap();
        assert!(
            v.speaker().unwrap().played.is_empty(),
            "Esc once mutes queued voice too"
        );

        // Without a speaker, voice out is simply dropped.
        let mut quiet: VoiceSession<FakeAudio, FakeAudio> = VoiceSession::new(FakeAudio::default(), None);
        brain.voice(&[1; 2]);
        c.pump(T).unwrap();
        quiet.tick(&mut c).unwrap();
        assert!(c.drain_voice_out().is_empty());
    }

    #[test]
    fn voice_live_toggle_is_refused_with_local_speech() {
        let (mut c, mut brain) = session(true);
        let mut v = voice(0);
        assert_eq!(v.set_live(&mut c, true, true).unwrap_err(), LIVE_REFUSED_LOCAL);
        assert!(!c.live());
        assert!(brain.drain().is_empty(), "nothing sent");

        let (mut c, mut brain) = session(false);
        v.set_live(&mut c, true, true).unwrap();
        assert!(c.live());
        let sent = brain.drain();
        assert_eq!(Brain::kinds(&sent), vec!["live.start"]);
        assert_eq!(sent[0].1["speak"], json!(true));
        v.set_live(&mut c, false, false).unwrap();
        assert!(!c.live());
        assert_eq!(Brain::kinds(&brain.drain()), vec!["live.stop"]);
        v.set_live(&mut c, false, false).unwrap();
        assert!(brain.drain().is_empty(), "already off");
    }

    #[test]
    fn voice_drop_closes_an_open_mic() {
        struct Spy(std::rc::Rc<std::cell::Cell<bool>>);
        impl AudioCapture for Spy {
            fn start(&mut self) -> Result<(), String> {
                self.0.set(true);
                Ok(())
            }
            fn read_chunk(&mut self, _: Duration) -> Result<Option<Vec<u8>>, String> {
                Ok(None)
            }
            fn stop(&mut self) -> Vec<Vec<u8>> {
                self.0.set(false);
                Vec::new()
            }
            fn is_open(&self) -> bool {
                self.0.get()
            }
            fn capped(&self) -> bool {
                false
            }
        }
        let open = std::rc::Rc::new(std::cell::Cell::new(false));
        let (mut c, _brain) = session(false);
        let mut v: VoiceSession<Spy, FakeAudio> = VoiceSession::new(Spy(open.clone()), None);
        v.ptt_down(&mut c).unwrap();
        assert!(open.get());
        drop(v);
        assert!(!open.get(), "the mic never outlives the session");
    }

    #[test]
    fn voice_failing_mic_after_audio_stops_the_session() {
        struct Flaky(usize);
        impl AudioCapture for Flaky {
            fn start(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn read_chunk(&mut self, _: Duration) -> Result<Option<Vec<u8>>, String> {
                self.0 += 1;
                if self.0 == 1 {
                    Ok(Some(vec![1; CHUNK_BYTES]))
                } else {
                    Err("device gone".into())
                }
            }
            fn stop(&mut self) -> Vec<Vec<u8>> {
                vec![vec![2; 10]]
            }
            fn is_open(&self) -> bool {
                false
            }
            fn capped(&self) -> bool {
                false
            }
        }
        let (mut c, mut brain) = session(false);
        let mut v: VoiceSession<Flaky, FakeAudio> = VoiceSession::new(Flaky(0), None);
        v.ptt_down(&mut c).unwrap();
        let err = v.tick(&mut c).unwrap_err();
        assert!(err.contains("device gone") && err.contains("stopped"), "{err}");
        assert!(c.stopped() && !v.is_talking());
        let sent = brain.drain();
        assert_eq!(Brain::audio_bytes(&sent), CHUNK_BYTES, "the tail is not sent");
        assert_eq!(Brain::kinds(&sent), vec!["computer.input.nack"]);
    }
}
