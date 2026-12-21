// web audio over the engine mixer: contexts, gain and buffer source nodes, and buffers decoded
// off the script thread

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::typed::ElementKind;
use super::*;
use crate::audio::{
    AnalyserTap, AudioDevice, AudioGraph, AudioGraphNode, AudioOutput, AudioRender,
    AudioWorkletNode as HostWorkletNode, AudioWorkletProcessor as HostWorkletProcessor,
    BiquadFilter, BiquadFilterType, BiquadParams, Clock, ConvolverNode as HostConvolverNode,
    DelayNode as HostDelayNode, DynamicsCompressorNode as HostCompressorNode,
    DynamicsCompressorParams, Route, StereoPannerNode as HostPannerNode, Voice,
    WaveShaperNode as HostWaveShaperNode, WaveShaperOversample, decode,
};
use crate::bridge::Waker;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioClass {
    BaseContext,
    Context,
    Node,
    Destination,
    Gain,
    ScheduledSource,
    BufferSource,
    BiquadFilter,
    DynamicsCompressor,
    Delay,
    StereoPanner,
    Panner,
    Listener,
    Analyser,
    Convolver,
    WaveShaper,
    MediaStreamDestination,
    MediaElementSource,
    Worklet,
    WorkletNode,
    WorkletPort,
    Param,
    ParamMap,
    Buffer,
}

// in order, so a parent's prototype exists before its children
const INTERFACES: &[(AudioClass, &str, Option<AudioClass>, u32)] = &[
    (AudioClass::BaseContext, "BaseAudioContext", None, 0),
    (
        AudioClass::Context,
        "AudioContext",
        Some(AudioClass::BaseContext),
        0,
    ),
    (AudioClass::Node, "AudioNode", None, 0),
    (
        AudioClass::Destination,
        "AudioDestinationNode",
        Some(AudioClass::Node),
        0,
    ),
    (AudioClass::Gain, "GainNode", Some(AudioClass::Node), 1),
    (
        AudioClass::ScheduledSource,
        "AudioScheduledSourceNode",
        Some(AudioClass::Node),
        0,
    ),
    (
        AudioClass::BufferSource,
        "AudioBufferSourceNode",
        Some(AudioClass::ScheduledSource),
        1,
    ),
    (
        AudioClass::BiquadFilter,
        "BiquadFilterNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::DynamicsCompressor,
        "DynamicsCompressorNode",
        Some(AudioClass::Node),
        1,
    ),
    (AudioClass::Delay, "DelayNode", Some(AudioClass::Node), 1),
    (
        AudioClass::StereoPanner,
        "StereoPannerNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::Analyser,
        "AnalyserNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::Convolver,
        "ConvolverNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::WaveShaper,
        "WaveShaperNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::MediaStreamDestination,
        "MediaStreamAudioDestinationNode",
        Some(AudioClass::Node),
        1,
    ),
    (
        AudioClass::MediaElementSource,
        "MediaElementAudioSourceNode",
        Some(AudioClass::Node),
        2,
    ),
    (AudioClass::Worklet, "AudioWorklet", None, 0),
    (
        AudioClass::WorkletNode,
        "AudioWorkletNode",
        Some(AudioClass::Node),
        2,
    ),
    (AudioClass::Param, "AudioParam", None, 0),
    (AudioClass::ParamMap, "AudioParamMap", None, 0),
    (AudioClass::Buffer, "AudioBuffer", None, 1),
    (AudioClass::Listener, "AudioListener", None, 0),
    (AudioClass::Panner, "PannerNode", Some(AudioClass::Node), 1),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioMember {
    SampleRate,
    CurrentTime,
    State,
    Destination,
    Listener,
    AudioWorklet,
    CreateGain,
    CreateBufferSource,
    CreateBiquadFilter,
    CreateDynamicsCompressor,
    CreateDelay,
    CreateStereoPanner,
    CreatePanner,
    CreateAnalyser,
    CreateConvolver,
    CreateWaveShaper,
    CreateMediaStreamDestination,
    CreateMediaElementSource,
    CreateBuffer,
    DecodeAudioData,
    Resume,
    Suspend,
    Close,
    Connect,
    Disconnect,
    Context,
    NumberOfInputs,
    NumberOfOutputs,
    ChannelCount,
    MaxChannelCount,
    Gain,
    Start,
    Stop,
    Buffer,
    SetBuffer,
    PlaybackRate,
    SourceDetune,
    Loop,
    SetLoop,
    LoopStart,
    SetLoopStart,
    LoopEnd,
    SetLoopEnd,
    BiquadType,
    SetBiquadType,
    BiquadFrequency,
    BiquadDetune,
    BiquadQ,
    BiquadGain,
    BiquadGetFrequencyResponse,
    CompressorThreshold,
    CompressorKnee,
    CompressorRatio,
    CompressorAttack,
    CompressorRelease,
    CompressorReduction,
    DelayTime,
    PannerPan,
    AnalyserFftSize,
    SetAnalyserFftSize,
    AnalyserFrequencyBinCount,
    AnalyserMinDecibels,
    SetAnalyserMinDecibels,
    AnalyserMaxDecibels,
    SetAnalyserMaxDecibels,
    AnalyserSmoothing,
    SetAnalyserSmoothing,
    AnalyserGetFloatFrequencyData,
    AnalyserGetByteFrequencyData,
    AnalyserGetFloatTimeDomainData,
    AnalyserGetByteTimeDomainData,
    ConvolverBuffer,
    SetConvolverBuffer,
    ConvolverNormalize,
    SetConvolverNormalize,
    WaveShaperCurve,
    SetWaveShaperCurve,
    WaveShaperOversample,
    SetWaveShaperOversample,
    MediaStreamDestStream,
    MediaElement,
    WorkletAddModule,
    WorkletParameters,
    WorkletPort,
    WorkletPortPostMessage,
    WorkletPortStart,
    WorkletPortClose,
    ListenerPosX,
    ListenerPosY,
    ListenerPosZ,
    ListenerFwdX,
    ListenerFwdY,
    ListenerFwdZ,
    ListenerUpX,
    ListenerUpY,
    ListenerUpZ,
    ListenerSetPosition,
    ListenerSetOrientation,
    SpatialPanningModel,
    SetSpatialPanningModel,
    SpatialDistanceModel,
    SetSpatialDistanceModel,
    SpatialRefDistance,
    SetSpatialRefDistance,
    SpatialMaxDistance,
    SetSpatialMaxDistance,
    SpatialRolloffFactor,
    SetSpatialRolloffFactor,
    SpatialConeInnerAngle,
    SetSpatialConeInnerAngle,
    SpatialConeOuterAngle,
    SetSpatialConeOuterAngle,
    SpatialConeOuterGain,
    SetSpatialConeOuterGain,
    SpatialPosX,
    SpatialPosY,
    SpatialPosZ,
    SpatialOrientX,
    SpatialOrientY,
    SpatialOrientZ,
    SpatialSetPosition,
    SpatialSetOrientation,
    ParamValue,
    SetParamValue,
    DefaultValue,
    MinValue,
    MaxValue,
    ParamSetValueAtTime,
    ParamLinearRampToValueAtTime,
    ParamExponentialRampToValueAtTime,
    ParamSetTargetAtTime,
    ParamCancelScheduledValues,
    ParamMapSize,
    ParamMapGet,
    ParamMapHas,
    ParamMapKeys,
    ParamMapValues,
    ParamMapEntries,
    ParamMapForEach,
    BufferRate,
    Length,
    Duration,
    NumberOfChannels,
    GetChannelData,
    CopyFromChannel,
    CopyToChannel,
}

#[derive(Clone, Copy)]
enum Member {
    Method(u32),
    Accessor(Option<AudioMember>),
}

const MEMBERS: &[(AudioClass, &str, AudioMember, Member)] = {
    use AudioClass as C;
    use AudioMember as M;
    use Member::{Accessor, Method};
    &[
        (C::BaseContext, "sampleRate", M::SampleRate, Accessor(None)),
        (
            C::BaseContext,
            "currentTime",
            M::CurrentTime,
            Accessor(None),
        ),
        (C::BaseContext, "state", M::State, Accessor(None)),
        (
            C::BaseContext,
            "destination",
            M::Destination,
            Accessor(None),
        ),
        (C::BaseContext, "listener", M::Listener, Accessor(None)),
        (
            C::BaseContext,
            "audioWorklet",
            M::AudioWorklet,
            Accessor(None),
        ),
        (C::BaseContext, "createGain", M::CreateGain, Method(0)),
        (
            C::BaseContext,
            "createBufferSource",
            M::CreateBufferSource,
            Method(0),
        ),
        (
            C::BaseContext,
            "createBiquadFilter",
            M::CreateBiquadFilter,
            Method(0),
        ),
        (
            C::BaseContext,
            "createDynamicsCompressor",
            M::CreateDynamicsCompressor,
            Method(0),
        ),
        (C::BaseContext, "createDelay", M::CreateDelay, Method(0)),
        (
            C::BaseContext,
            "createStereoPanner",
            M::CreateStereoPanner,
            Method(0),
        ),
        (C::BaseContext, "createPanner", M::CreatePanner, Method(0)),
        (
            C::BaseContext,
            "createAnalyser",
            M::CreateAnalyser,
            Method(0),
        ),
        (
            C::BaseContext,
            "createConvolver",
            M::CreateConvolver,
            Method(0),
        ),
        (
            C::BaseContext,
            "createWaveShaper",
            M::CreateWaveShaper,
            Method(0),
        ),
        (
            C::Context,
            "createMediaStreamDestination",
            M::CreateMediaStreamDestination,
            Method(0),
        ),
        (
            C::Context,
            "createMediaElementSource",
            M::CreateMediaElementSource,
            Method(1),
        ),
        (C::BaseContext, "createBuffer", M::CreateBuffer, Method(3)),
        (
            C::BaseContext,
            "decodeAudioData",
            M::DecodeAudioData,
            Method(1),
        ),
        (C::Context, "resume", M::Resume, Method(0)),
        (C::Context, "suspend", M::Suspend, Method(0)),
        (C::Context, "close", M::Close, Method(0)),
        (C::Node, "connect", M::Connect, Method(1)),
        (C::Node, "disconnect", M::Disconnect, Method(0)),
        (C::Node, "context", M::Context, Accessor(None)),
        (C::Node, "numberOfInputs", M::NumberOfInputs, Accessor(None)),
        (
            C::Node,
            "numberOfOutputs",
            M::NumberOfOutputs,
            Accessor(None),
        ),
        (C::Node, "channelCount", M::ChannelCount, Accessor(None)),
        (
            C::Destination,
            "maxChannelCount",
            M::MaxChannelCount,
            Accessor(None),
        ),
        (C::Gain, "gain", M::Gain, Accessor(None)),
        (C::ScheduledSource, "start", M::Start, Method(0)),
        (C::ScheduledSource, "stop", M::Stop, Method(0)),
        (
            C::BufferSource,
            "buffer",
            M::Buffer,
            Accessor(Some(M::SetBuffer)),
        ),
        (
            C::BufferSource,
            "playbackRate",
            M::PlaybackRate,
            Accessor(None),
        ),
        (C::BufferSource, "detune", M::SourceDetune, Accessor(None)),
        (C::BufferSource, "loop", M::Loop, Accessor(Some(M::SetLoop))),
        (
            C::BufferSource,
            "loopStart",
            M::LoopStart,
            Accessor(Some(M::SetLoopStart)),
        ),
        (
            C::BufferSource,
            "loopEnd",
            M::LoopEnd,
            Accessor(Some(M::SetLoopEnd)),
        ),
        (
            C::BiquadFilter,
            "type",
            M::BiquadType,
            Accessor(Some(M::SetBiquadType)),
        ),
        (
            C::BiquadFilter,
            "frequency",
            M::BiquadFrequency,
            Accessor(None),
        ),
        (C::BiquadFilter, "detune", M::BiquadDetune, Accessor(None)),
        (C::BiquadFilter, "Q", M::BiquadQ, Accessor(None)),
        (C::BiquadFilter, "gain", M::BiquadGain, Accessor(None)),
        (
            C::BiquadFilter,
            "getFrequencyResponse",
            M::BiquadGetFrequencyResponse,
            Method(3),
        ),
        (
            C::DynamicsCompressor,
            "threshold",
            M::CompressorThreshold,
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "knee",
            M::CompressorKnee,
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "ratio",
            M::CompressorRatio,
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "attack",
            M::CompressorAttack,
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "release",
            M::CompressorRelease,
            Accessor(None),
        ),
        (
            C::DynamicsCompressor,
            "reduction",
            M::CompressorReduction,
            Accessor(None),
        ),
        (C::Delay, "delayTime", M::DelayTime, Accessor(None)),
        (C::StereoPanner, "pan", M::PannerPan, Accessor(None)),
        (
            C::Analyser,
            "fftSize",
            M::AnalyserFftSize,
            Accessor(Some(M::SetAnalyserFftSize)),
        ),
        (
            C::Analyser,
            "frequencyBinCount",
            M::AnalyserFrequencyBinCount,
            Accessor(None),
        ),
        (
            C::Analyser,
            "minDecibels",
            M::AnalyserMinDecibels,
            Accessor(Some(M::SetAnalyserMinDecibels)),
        ),
        (
            C::Analyser,
            "maxDecibels",
            M::AnalyserMaxDecibels,
            Accessor(Some(M::SetAnalyserMaxDecibels)),
        ),
        (
            C::Analyser,
            "smoothingTimeConstant",
            M::AnalyserSmoothing,
            Accessor(Some(M::SetAnalyserSmoothing)),
        ),
        (
            C::Analyser,
            "getFloatFrequencyData",
            M::AnalyserGetFloatFrequencyData,
            Method(1),
        ),
        (
            C::Analyser,
            "getByteFrequencyData",
            M::AnalyserGetByteFrequencyData,
            Method(1),
        ),
        (
            C::Analyser,
            "getFloatTimeDomainData",
            M::AnalyserGetFloatTimeDomainData,
            Method(1),
        ),
        (
            C::Analyser,
            "getByteTimeDomainData",
            M::AnalyserGetByteTimeDomainData,
            Method(1),
        ),
        (C::Worklet, "addModule", M::WorkletAddModule, Method(1)),
        (
            C::WorkletNode,
            "parameters",
            M::WorkletParameters,
            Accessor(None),
        ),
        (C::WorkletNode, "port", M::WorkletPort, Accessor(None)),
        (
            C::WorkletPort,
            "postMessage",
            M::WorkletPortPostMessage,
            Method(1),
        ),
        (C::WorkletPort, "start", M::WorkletPortStart, Method(0)),
        (C::WorkletPort, "close", M::WorkletPortClose, Method(0)),
        (
            C::Param,
            "value",
            M::ParamValue,
            Accessor(Some(M::SetParamValue)),
        ),
        (C::Param, "defaultValue", M::DefaultValue, Accessor(None)),
        (C::Param, "minValue", M::MinValue, Accessor(None)),
        (C::Param, "maxValue", M::MaxValue, Accessor(None)),
        (
            C::Param,
            "setValueAtTime",
            M::ParamSetValueAtTime,
            Method(2),
        ),
        (
            C::Param,
            "linearRampToValueAtTime",
            M::ParamLinearRampToValueAtTime,
            Method(2),
        ),
        (
            C::Param,
            "exponentialRampToValueAtTime",
            M::ParamExponentialRampToValueAtTime,
            Method(2),
        ),
        (
            C::Param,
            "setTargetAtTime",
            M::ParamSetTargetAtTime,
            Method(3),
        ),
        (
            C::Param,
            "cancelScheduledValues",
            M::ParamCancelScheduledValues,
            Method(1),
        ),
        (C::ParamMap, "size", M::ParamMapSize, Accessor(None)),
        (C::ParamMap, "get", M::ParamMapGet, Method(1)),
        (C::ParamMap, "has", M::ParamMapHas, Method(1)),
        (C::ParamMap, "keys", M::ParamMapKeys, Method(0)),
        (C::ParamMap, "values", M::ParamMapValues, Method(0)),
        (C::ParamMap, "entries", M::ParamMapEntries, Method(0)),
        (C::ParamMap, "forEach", M::ParamMapForEach, Method(1)),
        (C::Buffer, "sampleRate", M::BufferRate, Accessor(None)),
        (C::Buffer, "length", M::Length, Accessor(None)),
        (C::Buffer, "duration", M::Duration, Accessor(None)),
        (
            C::Buffer,
            "numberOfChannels",
            M::NumberOfChannels,
            Accessor(None),
        ),
        (C::Buffer, "getChannelData", M::GetChannelData, Method(1)),
        (C::Buffer, "copyFromChannel", M::CopyFromChannel, Method(2)),
        (C::Buffer, "copyToChannel", M::CopyToChannel, Method(2)),
        (
            C::Convolver,
            "buffer",
            M::ConvolverBuffer,
            Accessor(Some(M::SetConvolverBuffer)),
        ),
        (
            C::Convolver,
            "normalize",
            M::ConvolverNormalize,
            Accessor(Some(M::SetConvolverNormalize)),
        ),
        (
            C::WaveShaper,
            "curve",
            M::WaveShaperCurve,
            Accessor(Some(M::SetWaveShaperCurve)),
        ),
        (
            C::WaveShaper,
            "oversample",
            M::WaveShaperOversample,
            Accessor(Some(M::SetWaveShaperOversample)),
        ),
        (
            C::MediaStreamDestination,
            "stream",
            M::MediaStreamDestStream,
            Accessor(None),
        ),
        (
            C::MediaElementSource,
            "mediaElement",
            M::MediaElement,
            Accessor(None),
        ),
        (C::Listener, "positionX", M::ListenerPosX, Accessor(None)),
        (C::Listener, "positionY", M::ListenerPosY, Accessor(None)),
        (C::Listener, "positionZ", M::ListenerPosZ, Accessor(None)),
        (C::Listener, "forwardX", M::ListenerFwdX, Accessor(None)),
        (C::Listener, "forwardY", M::ListenerFwdY, Accessor(None)),
        (C::Listener, "forwardZ", M::ListenerFwdZ, Accessor(None)),
        (C::Listener, "upX", M::ListenerUpX, Accessor(None)),
        (C::Listener, "upY", M::ListenerUpY, Accessor(None)),
        (C::Listener, "upZ", M::ListenerUpZ, Accessor(None)),
        (
            C::Listener,
            "setPosition",
            M::ListenerSetPosition,
            Method(3),
        ),
        (
            C::Listener,
            "setOrientation",
            M::ListenerSetOrientation,
            Method(6),
        ),
        (
            C::Panner,
            "panningModel",
            M::SpatialPanningModel,
            Accessor(Some(M::SetSpatialPanningModel)),
        ),
        (
            C::Panner,
            "distanceModel",
            M::SpatialDistanceModel,
            Accessor(Some(M::SetSpatialDistanceModel)),
        ),
        (
            C::Panner,
            "refDistance",
            M::SpatialRefDistance,
            Accessor(Some(M::SetSpatialRefDistance)),
        ),
        (
            C::Panner,
            "maxDistance",
            M::SpatialMaxDistance,
            Accessor(Some(M::SetSpatialMaxDistance)),
        ),
        (
            C::Panner,
            "rolloffFactor",
            M::SpatialRolloffFactor,
            Accessor(Some(M::SetSpatialRolloffFactor)),
        ),
        (
            C::Panner,
            "coneInnerAngle",
            M::SpatialConeInnerAngle,
            Accessor(Some(M::SetSpatialConeInnerAngle)),
        ),
        (
            C::Panner,
            "coneOuterAngle",
            M::SpatialConeOuterAngle,
            Accessor(Some(M::SetSpatialConeOuterAngle)),
        ),
        (
            C::Panner,
            "coneOuterGain",
            M::SpatialConeOuterGain,
            Accessor(Some(M::SetSpatialConeOuterGain)),
        ),
        (C::Panner, "positionX", M::SpatialPosX, Accessor(None)),
        (C::Panner, "positionY", M::SpatialPosY, Accessor(None)),
        (C::Panner, "positionZ", M::SpatialPosZ, Accessor(None)),
        (C::Panner, "orientationX", M::SpatialOrientX, Accessor(None)),
        (C::Panner, "orientationY", M::SpatialOrientY, Accessor(None)),
        (C::Panner, "orientationZ", M::SpatialOrientZ, Accessor(None)),
        (C::Panner, "setPosition", M::SpatialSetPosition, Method(3)),
        (
            C::Panner,
            "setOrientation",
            M::SpatialSetOrientation,
            Method(3),
        ),
    ]
};

pub(super) struct AudioInterfaces(Vec<(AudioClass, ObjectHandle)>);

impl AudioInterfaces {
    fn prototype(&self, class: AudioClass) -> ObjectHandle {
        self.0
            .iter()
            .find(|(each, _)| *each == class)
            .map(|(_, prototype)| prototype.clone())
            .expect("every audio interface has a prototype")
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn define_audio_members(build: &Builder, class: AudioClass, prototype: &ObjectHandle) {
    for &(_, key, member, kind) in MEMBERS.iter().filter(|entry| entry.0 == class) {
        let function = |native: AudioMember, name: &str, length: u32| {
            Value::Object(build.function(Native::Audio(native), name, length))
        };
        let property = match kind {
            Member::Method(length) => Property {
                enumerable: true,
                ..Property::data(function(member, key, length))
            },
            Member::Accessor(setter) => Property {
                slot: Slot::accessor(
                    Some(function(member, &format!("get {key}"), 0)),
                    setter.map(|setter| function(setter, &format!("set {key}"), 1)),
                ),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        };
        prototype.borrow_mut().define(key.to_string(), property);
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn create(
    build: &Builder,
    event_target: &ObjectHandle,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> AudioInterfaces {
    let mut prototypes: Vec<(AudioClass, ObjectHandle)> = Vec::new();
    for &(class, name, parent, length) in INTERFACES {
        let base = match parent {
            Some(parent) => AudioInterfaces(prototypes.clone()).prototype(parent),
            None if matches!(
                class,
                AudioClass::Param
                    | AudioClass::Buffer
                    | AudioClass::Worklet
                    | AudioClass::ParamMap
                    | AudioClass::Listener
            ) =>
            {
                object_prototype.clone()
            }
            None => event_target.clone(),
        };
        let prototype = new_object(JsObject::with_prototype(Some(base), ObjectClass::Ordinary));
        define_audio_members(build, class, &prototype);
        prototype.borrow_mut().define(
            "@@toStringTag".to_string(),
            Property::hidden(Value::String(name.into())),
        );
        let constructor =
            build.constructor(Native::AudioConstructor(class), name, length, &prototype);
        globals.push((name, Value::Object(constructor)));
        prototypes.push((class, prototype));
    }
    let port_proto = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    define_audio_members(build, AudioClass::WorkletPort, &port_proto);
    port_proto.borrow_mut().define(
        "@@toStringTag".to_string(),
        Property::hidden(Value::String("MessagePort".into())),
    );
    prototypes.push((AudioClass::WorkletPort, port_proto));
    AudioInterfaces(prototypes)
}

pub(super) fn class_name(class: AudioClass) -> &'static str {
    INTERFACES
        .iter()
        .find(|entry| entry.0 == class)
        .map_or("AudioNode", |entry| entry.1)
}

fn inherits(class: AudioClass, ancestor: AudioClass) -> bool {
    let mut current = Some(class);
    while let Some(each) = current {
        if each == ancestor {
            return true;
        }
        current = INTERFACES
            .iter()
            .find(|entry| entry.0 == each)
            .and_then(|entry| entry.2);
    }
    false
}

fn owner(member: AudioMember) -> AudioClass {
    MEMBERS
        .iter()
        .find(|entry| {
            entry.2 == member
                || matches!(entry.3, Member::Accessor(Some(setter)) if setter == member)
        })
        .map(|entry| entry.0)
        .expect("every audio member is in the table")
}

fn object_id(object: &ObjectHandle) -> Option<u32> {
    match object.borrow().class {
        ObjectClass::EventTarget(id) => Some(id),
        _ => None,
    }
}

fn audio_id(value: &Value) -> Option<u32> {
    match value {
        Value::Object(object) => object_id(object),
        _ => None,
    }
}

fn to_u32(number: f64) -> u32 {
    if number.is_finite() {
        number.trunc().rem_euclid(4_294_967_296.0) as u32
    } else {
        0
    }
}

fn read_floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect()
}

fn write_floats(bytes: &mut [u8], samples: &[f32]) {
    for (slot, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples) {
        *slot = sample.to_le_bytes();
    }
}

type Decoded = (u64, Option<Vec<Vec<f32>>>);

#[derive(Clone, Debug)]
struct WorkletParamDesc {
    name: String,
    default_value: f32,
    min_value: f32,
    max_value: f32,
}

type WorkletModuleResult = Result<Vec<(String, Vec<WorkletParamDesc>)>, String>;

enum WorkletCommand {
    AddModule {
        source: String,
        reply: Sender<WorkletModuleResult>,
    },
    CreateProcessor {
        id: u64,
        name: String,
        options: CloneValue,
        reply: Sender<Result<(), String>>,
    },
    PostToProcessor {
        id: u64,
        message: CloneValue,
    },
    Process {
        id: u64,
        inputs: Vec<f32>,
        channels: usize,
        frames: usize,
        sample_rate: u32,
        params: Vec<(String, f32)>,
        reply: Sender<Result<(Vec<f32>, bool), String>>,
    },
    Shutdown,
}

enum WorkletEvent {
    PortMessage {
        processor_id: u64,
        message: CloneValue,
    },
    ProcessorError {
        node_id: u32,
        message: String,
    },
}

#[derive(Clone)]
struct JsWorkletHandle {
    tx: SyncSender<WorkletCommand>,
    id: u64,
    node_id: u32,
    param_shared: Arc<Mutex<Vec<(String, f32)>>>,
    events: Sender<WorkletEvent>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl HostWorkletProcessor for JsWorkletHandle {
    fn process(&mut self, inputs: &[&[f32]], outputs: &mut [&mut [f32]], sample_rate: u32) -> bool {
        if !self.active.load(Ordering::Acquire) || self.stop.load(Ordering::Acquire) {
            return false;
        }
        let channels = outputs.len();
        let frames = outputs.first().map_or(0, |ch| ch.len());
        if channels == 0 || frames == 0 {
            return true;
        }
        let mut flat_in = Vec::with_capacity(channels * frames);
        for ch in 0..channels {
            if let Some(plane) = inputs.get(ch) {
                flat_in.extend_from_slice(&plane[..frames.min(plane.len())]);
                if plane.len() < frames {
                    flat_in.resize(flat_in.len() + (frames - plane.len()), 0.0);
                }
            } else {
                flat_in.resize(flat_in.len() + frames, 0.0);
            }
        }
        let params = self
            .param_shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (reply_tx, reply_rx) = channel();
        if self
            .tx
            .send(WorkletCommand::Process {
                id: self.id,
                inputs: flat_in,
                channels,
                frames,
                sample_rate,
                params,
                reply: reply_tx,
            })
            .is_err()
        {
            self.active.store(false, Ordering::Release);
            return false;
        }
        match reply_rx.recv() {
            Ok(Ok((out_flat, keep_alive))) => {
                for (ch, plane) in outputs.iter_mut().enumerate() {
                    let start = ch * frames;
                    let end = start + frames;
                    if end <= out_flat.len() {
                        plane.copy_from_slice(&out_flat[start..end]);
                    }
                }
                if !keep_alive {
                    self.active.store(false, Ordering::Release);
                }
                keep_alive
            }
            Ok(Err(message)) => {
                self.active.store(false, Ordering::Release);
                let _ = self.events.send(WorkletEvent::ProcessorError {
                    node_id: self.node_id,
                    message,
                });
                false
            }
            Err(_) => {
                self.active.store(false, Ordering::Release);
                false
            }
        }
    }
}

struct WorkletHost {
    tx: SyncSender<WorkletCommand>,
    event_tx: Sender<WorkletEvent>,
    event_rx: Receiver<WorkletEvent>,
    registered: HashMap<String, Vec<WorkletParamDesc>>,
    next_processor_id: u64,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for WorkletHost {
    fn drop(&mut self) {
        // mark stop before try_send so a full channel still wakes and exits cleanly
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(WorkletCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

const WORKLET_BOOTSTRAP_JS: &str = r#"
globalThis.currentFrame = 0;
globalThis.currentTime = 0;
const __ceriRegistry = new Map();
const __ceriInstances = new Map();
let __ceriCreatingId = 0;
function __ceriMakePort(id) {
    return {
        onmessage: null,
        _listeners: [],
        postMessage(data) { __ceriPortPost(id, data); },
        addEventListener(type, fn) {
            if (type === "message" && typeof fn === "function") this._listeners.push(fn);
        },
        removeEventListener(type, fn) {
            if (type === "message") this._listeners = this._listeners.filter(f => f !== fn);
        },
        start() {},
        close() {}
    };
}
class AudioWorkletProcessor {
    constructor() {
        this.port = __ceriMakePort(__ceriCreatingId);
    }
}
globalThis.AudioWorkletProcessor = AudioWorkletProcessor;
globalThis.registerProcessor = function registerProcessor(name, ctor) {
    if (typeof name !== "string" || name.length === 0) {
        throw new DOMException("Processor name must be a non-empty string", "NotSupportedError");
    }
    if (typeof ctor !== "function") {
        throw new TypeError("Processor constructor must be a function");
    }
    if (__ceriRegistry.has(name)) {
        throw new DOMException("Processor '" + name + "' is already registered", "NotSupportedError");
    }
    const raw = ctor.parameterDescriptors;
    const descs = [];
    if (Array.isArray(raw)) {
        for (const d of raw) {
            if (!d || typeof d.name !== "string") continue;
            const def = Number.isFinite(d.defaultValue) ? d.defaultValue : 0;
            const min = Number.isFinite(d.minValue) ? d.minValue : -3.4028234663852886e38;
            const max = Number.isFinite(d.maxValue) ? d.maxValue : 3.4028234663852886e38;
            descs.push([d.name, def, min, max]);
        }
    }
    __ceriRegistry.set(name, { ctor, descs });
};
globalThis.__ceriListProcessors = function() {
    const out = [];
    for (const [name, entry] of __ceriRegistry.entries()) {
        out.push([name, entry.descs]);
    }
    return out;
};
globalThis.__ceriWorkletCreate = function(id, name, options) {
    const entry = __ceriRegistry.get(name);
    if (!entry) throw new DOMException("Unknown AudioWorkletProcessor '" + name + "'", "InvalidStateError");
    __ceriCreatingId = id;
    let inst;
    try {
        inst = new entry.ctor(options || {});
    } finally {
        __ceriCreatingId = 0;
    }
    __ceriInstances.set(id, inst);
};
globalThis.__ceriWorkletDeliver = function(id, data) {
    const inst = __ceriInstances.get(id);
    if (!inst || !inst.port) return;
    const ev = { type: "message", data };
    if (typeof inst.port.onmessage === "function") inst.port.onmessage(ev);
    for (const fn of inst.port._listeners.slice()) fn(ev);
};
globalThis.__ceriWorkletProcess = function(id, inArr, channels, frames, paramNames, paramVals, rate) {
    const inst = __ceriInstances.get(id);
    if (!inst || typeof inst.process !== "function") return [false, new Float32Array(channels * frames)];
    globalThis.sampleRate = rate;
    globalThis.currentTime = globalThis.currentFrame / rate;
    const inChs = [];
    const outChs = [];
    for (let ch = 0; ch < channels; ch++) {
        inChs.push(inArr.subarray(ch * frames, (ch + 1) * frames));
        outChs.push(new Float32Array(frames));
    }
    const params = Object.create(null);
    for (let i = 0; i < paramNames.length; i++) {
        const a = new Float32Array(1);
        a[0] = paramVals[i];
        params[paramNames[i]] = a;
    }
    const keepAlive = Boolean(inst.process([inChs], [outChs], params));
    globalThis.currentFrame += frames;
    globalThis.currentTime = globalThis.currentFrame / rate;
    const flat = new Float32Array(channels * frames);
    for (let ch = 0; ch < channels; ch++) {
        flat.set(outChs[ch], ch * frames);
    }
    return [keepAlive, flat];
};
"#;

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_thread_main(
    rate: u32,
    rx: Receiver<WorkletCommand>,
    event_tx: Sender<WorkletEvent>,
    stop: Arc<AtomicBool>,
) {
    let Ok(document) = crate::dom::Document::parse("<html><body></body></html>") else {
        return;
    };
    let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
    runtime.audio.worklet_port_out = Some(event_tx.clone());
    let post_fn = runtime.native_function(Native::AudioWorkletPortPost, "__ceriPortPost", 2);
    runtime
        .global
        .borrow_mut()
        .values
        .insert("__ceriPortPost".to_string(), post_fn);
    runtime
        .global
        .borrow_mut()
        .values
        .insert("sampleRate".to_string(), Value::Number(f64::from(rate)));
    if runtime.execute(WORKLET_BOOTSTRAP_JS).is_err() {
        return;
    }
    while !stop.load(Ordering::SeqCst) {
        let Ok(cmd) = rx.recv() else {
            break;
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match cmd {
            WorkletCommand::Shutdown => break,
            WorkletCommand::AddModule { source, reply } => {
                let res = worklet_exec_add_module(&mut runtime, &source);
                let _ = reply.send(res);
            }
            WorkletCommand::CreateProcessor {
                id,
                name,
                options,
                reply,
            } => {
                let res = worklet_exec_create(&mut runtime, id, &name, options);
                let _ = reply.send(res);
            }
            WorkletCommand::PostToProcessor { id, message } => {
                let _ = worklet_exec_deliver(&mut runtime, id, message);
            }
            WorkletCommand::Process {
                id,
                inputs,
                channels,
                frames,
                sample_rate,
                params,
                reply,
            } => {
                let res = worklet_exec_process(
                    &mut runtime,
                    id,
                    &inputs,
                    channels,
                    frames,
                    sample_rate,
                    &params,
                );
                let _ = reply.send(res);
            }
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_exec_add_module(
    runtime: &mut ScriptRuntime,
    source: &str,
) -> Result<Vec<(String, Vec<WorkletParamDesc>)>, String> {
    runtime.execute(source).map_err(|e| e.message)?;
    let list_fn = runtime
        .global
        .borrow()
        .values
        .get("__ceriListProcessors")
        .cloned()
        .unwrap_or(Value::Undefined);
    let listed = runtime
        .call_function(list_fn, Value::Undefined, Vec::new())
        .map_err(|e| e.message)?;
    let entries = runtime.iterate_to_vec(listed).map_err(|e| e.message)?;
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let pair = runtime.iterate_to_vec(entry).map_err(|e| e.message)?;
        let name = pair.first().map(Value::string_value).unwrap_or_default();
        let raw_descs = pair
            .get(1)
            .cloned()
            .map(|v| runtime.iterate_to_vec(v))
            .transpose()
            .map_err(|e| e.message)?
            .unwrap_or_default();
        let mut descs = Vec::with_capacity(raw_descs.len());
        for d in raw_descs {
            let fields = runtime.iterate_to_vec(d).map_err(|e| e.message)?;
            if fields.len() >= 4 {
                descs.push(WorkletParamDesc {
                    name: fields[0].string_value(),
                    default_value: fields[1].number().unwrap_or(0.0) as f32,
                    min_value: fields[2].number().unwrap_or(f64::from(f32::MIN)) as f32,
                    max_value: fields[3].number().unwrap_or(f64::from(f32::MAX)) as f32,
                });
            }
        }
        out.push((name, descs));
    }
    Ok(out)
}

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_exec_create(
    runtime: &mut ScriptRuntime,
    id: u64,
    name: &str,
    options: CloneValue,
) -> Result<(), String> {
    let opts_val = options.into_value().map_err(|e| e.message)?;
    let create_fn = runtime
        .global
        .borrow()
        .values
        .get("__ceriWorkletCreate")
        .cloned()
        .unwrap_or(Value::Undefined);
    runtime
        .call_function(
            create_fn,
            Value::Undefined,
            vec![
                Value::Number(id as f64),
                Value::String(name.into()),
                opts_val,
            ],
        )
        .map_err(|e| e.message)?;
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_exec_deliver(
    runtime: &mut ScriptRuntime,
    id: u64,
    message: CloneValue,
) -> Result<(), String> {
    let data = message.into_value().map_err(|e| e.message)?;
    let deliver_fn = runtime
        .global
        .borrow()
        .values
        .get("__ceriWorkletDeliver")
        .cloned()
        .unwrap_or(Value::Undefined);
    runtime
        .call_function(
            deliver_fn,
            Value::Undefined,
            vec![Value::Number(id as f64), data],
        )
        .map_err(|e| e.message)?;
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
fn worklet_exec_process(
    runtime: &mut ScriptRuntime,
    id: u64,
    inputs: &[f32],
    channels: usize,
    frames: usize,
    sample_rate: u32,
    params: &[(String, f32)],
) -> Result<(Vec<f32>, bool), String> {
    let mut in_bytes = Vec::with_capacity(inputs.len() * 4);
    for &sample in inputs {
        in_bytes.extend_from_slice(&sample.to_le_bytes());
    }
    let byte_len = in_bytes.len();
    let in_ta = typed::new_typed(
        ElementKind::Float32,
        Rc::new(RefCell::new(in_bytes.into())),
        0,
        byte_len,
    );
    let p_names = ScriptRuntime::new_array(
        params
            .iter()
            .map(|(n, _)| Value::String(n.clone().into()))
            .collect(),
    );
    let p_vals = ScriptRuntime::new_array(
        params
            .iter()
            .map(|(_, v)| Value::Number(f64::from(*v)))
            .collect(),
    );
    let run_fn = runtime
        .global
        .borrow()
        .values
        .get("__ceriWorkletProcess")
        .cloned()
        .unwrap_or(Value::Undefined);
    let res = runtime
        .call_function(
            run_fn,
            Value::Undefined,
            vec![
                Value::Number(id as f64),
                in_ta,
                Value::Number(channels as f64),
                Value::Number(frames as f64),
                p_names,
                p_vals,
                Value::Number(f64::from(sample_rate)),
            ],
        )
        .map_err(|e| e.message)?;
    let pair = runtime.iterate_to_vec(res).map_err(|e| e.message)?;
    let keep_alive = pair.first().is_some_and(Value::truthy);
    let out_samples = match pair.get(1) {
        Some(Value::TypedArray(ta)) => {
            let view = ta.borrow();
            let buf = view.buffer.borrow();
            let slice = buf
                .slice(super::typed::byte_range(&view))
                .unwrap_or_default();
            read_floats(&slice)
        }
        _ => vec![0.0; channels * frames],
    };
    Ok((out_samples, keep_alive))
}

impl WorkletHost {
    fn spawn(rate: u32) -> Result<Self, String> {
        let (tx, rx) = sync_channel(64);
        let (event_tx, event_rx) = channel();
        let ev_tx_thread = event_tx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = std::thread::Builder::new()
            .name("ceri-audio-worklet".to_string())
            .spawn(move || worklet_thread_main(rate, rx, ev_tx_thread, stop_thread))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            event_tx,
            event_rx,
            registered: HashMap::default(),
            next_processor_id: 1,
            stop,
            thread: Some(thread),
        })
    }
}

#[derive(Default)]
pub(super) struct AudioState {
    device: Option<Rc<dyn AudioDevice>>,
    waker: Option<Waker>,
    muted: bool,
    objects: HashMap<u32, AudioObject>,
    decodes: Vec<Decoding>,
    next_decode: u64,
    finished: Option<(Sender<Decoded>, Receiver<Decoded>)>,
    worklet_port_out: Option<Sender<WorkletEvent>>,
}

impl AudioState {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for object in self.objects.values() {
            match object {
                AudioObject::Context(ctx) => {
                    tracer.mark_object(ctx.destination.clone());
                    tracer.mark_object(ctx.worklet.clone());
                    tracer.mark_object(ctx.listener.clone());
                }
                AudioObject::Node(node) => {
                    for (_, out) in &node.outputs {
                        tracer.mark_object(out.clone());
                    }
                    match &node.kind {
                        NodeKind::Destination
                        | NodeKind::Analyser(_)
                        | NodeKind::MediaElement(_) => {}
                        NodeKind::Gain(param) => tracer.mark_object(param.clone()),
                        NodeKind::Source(src) => {
                            if let Some(buf) = &src.buffer {
                                tracer.mark_object(buf.clone());
                            }
                            tracer.mark_object(src.rate.clone());
                            tracer.mark_object(src.detune.clone());
                        }
                        NodeKind::Biquad(bq) => {
                            tracer.mark_object(bq.frequency.clone());
                            tracer.mark_object(bq.detune.clone());
                            tracer.mark_object(bq.q.clone());
                            tracer.mark_object(bq.gain.clone());
                        }
                        NodeKind::Compressor(comp) => {
                            tracer.mark_object(comp.threshold.clone());
                            tracer.mark_object(comp.knee.clone());
                            tracer.mark_object(comp.ratio.clone());
                            tracer.mark_object(comp.attack.clone());
                            tracer.mark_object(comp.release.clone());
                        }
                        NodeKind::Delay(delay) => tracer.mark_object(delay.delay_time.clone()),
                        NodeKind::Panner(panner) => tracer.mark_object(panner.pan.clone()),
                        NodeKind::SpatialPanner(sp) => {
                            tracer.mark_object(sp.position_x.clone());
                            tracer.mark_object(sp.position_y.clone());
                            tracer.mark_object(sp.position_z.clone());
                            tracer.mark_object(sp.orientation_x.clone());
                            tracer.mark_object(sp.orientation_y.clone());
                            tracer.mark_object(sp.orientation_z.clone());
                        }
                        NodeKind::Convolver(conv) => {
                            if let Some(buf) = &conv.buffer {
                                tracer.mark_object(buf.clone());
                            }
                        }
                        NodeKind::WaveShaper(ws) => {
                            if let Some(view) = &ws.curve_view {
                                tracer.trace_typed_array(view);
                            }
                        }
                        NodeKind::MediaStreamDestination(stream) => {
                            tracer.mark_object(stream.clone());
                        }
                        NodeKind::Worklet(wn) => {
                            tracer.mark_object(wn.params_map.clone());
                            tracer.mark_object(wn.port.clone());
                            for (_, p) in &wn.param_entries {
                                tracer.mark_object(p.clone());
                            }
                        }
                    }
                }
                AudioObject::Listener(l) => {
                    tracer.mark_object(l.position_x.clone());
                    tracer.mark_object(l.position_y.clone());
                    tracer.mark_object(l.position_z.clone());
                    tracer.mark_object(l.forward_x.clone());
                    tracer.mark_object(l.forward_y.clone());
                    tracer.mark_object(l.forward_z.clone());
                    tracer.mark_object(l.up_x.clone());
                    tracer.mark_object(l.up_y.clone());
                    tracer.mark_object(l.up_z.clone());
                }
                AudioObject::Worklet(_) | AudioObject::WorkletPort(_) | AudioObject::Param(_) => {}
                AudioObject::ParamMap(map) => {
                    for (_, p) in &map.entries {
                        tracer.mark_object(p.clone());
                    }
                }
                AudioObject::Buffer(buf) => {
                    for view in buf.views.iter().flatten() {
                        tracer.trace_typed_array(view);
                    }
                }
            }
        }
        for decode in &self.decodes {
            tracer.trace_promise(&decode.promise);
            tracer.trace_value(&decode.success);
            tracer.trace_value(&decode.failure);
        }
    }
}

struct Decoding {
    key: u64,
    promise: PromiseHandle,
    success: Value,
    failure: Value,
    rate: u32,
}

enum AudioObject {
    Context(ContextState),
    Node(NodeState),
    Listener(ListenerState),
    Worklet(u32),
    WorkletPort(WorkletPortState),
    Param(ParamState),
    ParamMap(ParamMapState),
    Buffer(BufferState),
}

struct ListenerState {
    context: u32,
    position_x: ObjectHandle,
    position_y: ObjectHandle,
    position_z: ObjectHandle,
    forward_x: ObjectHandle,
    forward_y: ObjectHandle,
    forward_z: ObjectHandle,
    up_x: ObjectHandle,
    up_y: ObjectHandle,
    up_z: ObjectHandle,
}

#[derive(Clone, Copy)]
struct SpatialSnapshot {
    pos: [f64; 3],
    fwd: [f64; 3],
    up: [f64; 3],
}

#[derive(Clone, Copy)]
struct SpatialParams {
    hrtf: bool,
    distance_model: &'static str,
    ref_distance: f64,
    max_distance: f64,
    rolloff_factor: f64,
    cone_inner_angle: f64,
    cone_outer_angle: f64,
    cone_outer_gain: f64,
    pos: [f64; 3],
    orient: [f64; 3],
    listener: SpatialSnapshot,
}

impl Default for SpatialParams {
    fn default() -> Self {
        Self {
            hrtf: false,
            distance_model: "inverse",
            ref_distance: 1.0,
            max_distance: 10_000.0,
            rolloff_factor: 1.0,
            cone_inner_angle: 360.0,
            cone_outer_angle: 360.0,
            cone_outer_gain: 0.0,
            pos: [0.0, 0.0, 0.0],
            orient: [1.0, 0.0, 0.0],
            listener: SpatialSnapshot {
                pos: [0.0, 0.0, 0.0],
                fwd: [0.0, 0.0, -1.0],
                up: [0.0, 1.0, 0.0],
            },
        }
    }
}

fn vec3_dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn vec3_cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn vec3_norm(v: [f64; 3], fallback: [f64; 3]) -> [f64; 3] {
    let len = vec3_dot(v, v).sqrt();
    if len > 1e-9 && len.is_finite() {
        [v[0] / len, v[1] / len, v[2] / len]
    } else {
        fallback
    }
}

fn compute_spatial_pan_and_atten(params: &SpatialParams) -> (f64, f64) {
    let f = vec3_norm(params.listener.fwd, [0.0, 0.0, -1.0]);
    let u_in = vec3_norm(params.listener.up, [0.0, 1.0, 0.0]);
    let r_raw = vec3_cross(f, u_in);
    let r = vec3_norm(r_raw, [1.0, 0.0, 0.0]);
    let u = vec3_cross(r, f);

    let d = [
        params.pos[0] - params.listener.pos[0],
        params.pos[1] - params.listener.pos[1],
        params.pos[2] - params.listener.pos[2],
    ];
    let dist = vec3_dot(d, d).sqrt();

    let distance_gain = match params.distance_model {
        "linear" => {
            let roll = params.rolloff_factor.clamp(0.0, 1.0);
            let range = params.max_distance - params.ref_distance;
            if range <= 0.0 {
                1.0
            } else {
                let d_clamp = dist.clamp(params.ref_distance, params.max_distance);
                (1.0 - roll * (d_clamp - params.ref_distance) / range).clamp(0.0, 1.0)
            }
        }
        "exponential" => {
            if params.ref_distance <= 0.0 {
                1.0
            } else {
                let d_clamp = dist.max(params.ref_distance);
                (d_clamp / params.ref_distance)
                    .powf(-params.rolloff_factor)
                    .clamp(0.0, 1.0)
            }
        }
        _ => {
            if params.ref_distance <= 0.0 {
                0.0
            } else {
                let d_clamp = dist.max(params.ref_distance);
                let den =
                    params.ref_distance + params.rolloff_factor * (d_clamp - params.ref_distance);
                if den > 0.0 {
                    (params.ref_distance / den).min(1.0)
                } else {
                    1.0
                }
            }
        }
    };

    let s_to_l = [-d[0], -d[1], -d[2]];
    let s_len = vec3_dot(s_to_l, s_to_l).sqrt();
    let o_len = vec3_dot(params.orient, params.orient).sqrt();
    let cone_gain = if s_len < 1e-9
        || o_len < 1e-9
        || (params.cone_inner_angle >= 360.0 && params.cone_outer_angle >= 360.0)
    {
        1.0
    } else {
        let cos_theta = (vec3_dot(s_to_l, params.orient) / (s_len * o_len)).clamp(-1.0, 1.0);
        let abs_angle = 2.0 * cos_theta.acos().to_degrees();
        if abs_angle <= params.cone_inner_angle {
            1.0
        } else if abs_angle >= params.cone_outer_angle {
            params.cone_outer_gain.clamp(0.0, 1.0)
        } else if params.cone_outer_angle > params.cone_inner_angle {
            let t = (abs_angle - params.cone_inner_angle)
                / (params.cone_outer_angle - params.cone_inner_angle);
            1.0 + (params.cone_outer_gain.clamp(0.0, 1.0) - 1.0) * t
        } else {
            1.0
        }
    };

    let du = vec3_dot(d, u);
    let proj = [d[0] - u[0] * du, d[1] - u[1] * du, d[2] - u[2] * du];
    let proj_len = vec3_dot(proj, proj).sqrt();
    let pan = if proj_len < 1e-9 {
        0.0
    } else {
        let sin_az = (vec3_dot(proj, r) / proj_len).clamp(-1.0, 1.0);
        (sin_az.asin() / std::f64::consts::FRAC_PI_2).clamp(-1.0, 1.0)
    };

    let hrtf_bias = if params.hrtf && pan.abs() > 0.05 {
        1.0 - 0.04 * pan.abs()
    } else {
        1.0
    };
    (pan, (distance_gain * cone_gain * hrtf_bias).clamp(0.0, 1.0))
}

#[derive(Clone)]
struct SpatialPannerProcessor {
    shared: Arc<Mutex<SpatialParams>>,
}

impl HostWorkletProcessor for SpatialPannerProcessor {
    #[cfg_attr(debug_assertions, inline(never))]
    fn process(
        &mut self,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        _sample_rate: u32,
    ) -> bool {
        let params = *self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        let (pan, atten) = compute_spatial_pan_and_atten(&params);
        let frames = outputs.first().map_or(0, |ch| ch.len());
        if outputs.len() >= 2 && inputs.len() >= 2 {
            let (out_l, rest) = outputs.split_at_mut(1);
            let out_l = &mut out_l[0];
            let out_r = &mut rest[0];
            let in_l = inputs[0];
            let in_r = inputs[1];
            if pan <= 0.0 {
                let x = pan + 1.0;
                let (gain_r, gain_l) = (x * std::f64::consts::FRAC_PI_2).sin_cos();
                for i in 0..frames {
                    let l = f64::from(in_l[i]);
                    let r = f64::from(in_r[i]);
                    out_l[i] = ((l + r * gain_l) * atten) as f32;
                    out_r[i] = (r * gain_r * atten) as f32;
                }
            } else {
                let x = pan;
                let (gain_r, gain_l) = (x * std::f64::consts::FRAC_PI_2).sin_cos();
                for i in 0..frames {
                    let l = f64::from(in_l[i]);
                    let r = f64::from(in_r[i]);
                    out_l[i] = (l * gain_l * atten) as f32;
                    out_r[i] = ((r + l * gain_r) * atten) as f32;
                }
            }
        } else {
            for (ch, out) in outputs.iter_mut().enumerate() {
                if let Some(inp) = inputs.get(ch) {
                    for (slot, &s) in out.iter_mut().zip(inp.iter()) {
                        *slot = (f64::from(s) * atten) as f32;
                    }
                }
            }
        }
        true
    }
}

struct SpatialPannerNodeState {
    panning_model: &'static str,
    distance_model: &'static str,
    ref_distance: f64,
    max_distance: f64,
    rolloff_factor: f64,
    cone_inner_angle: f64,
    cone_outer_angle: f64,
    cone_outer_gain: f64,
    position_x: ObjectHandle,
    position_y: ObjectHandle,
    position_z: ObjectHandle,
    orientation_x: ObjectHandle,
    orientation_y: ObjectHandle,
    orientation_z: ObjectHandle,
    shared: Arc<Mutex<SpatialParams>>,
}

struct WorkletPortState {
    context: u32,
    processor_id: u64,
    closed: bool,
}

struct ParamMapState {
    entries: Vec<(String, ObjectHandle)>,
}

struct ContextState {
    render: AudioRender,
    output: Option<Box<dyn AudioOutput>>,
    rate: u32,
    state: &'static str,
    destination: ObjectHandle,
    worklet: ObjectHandle,
    listener: ObjectHandle,
    playing: Vec<u32>,
    graph: Arc<Mutex<AudioGraph>>,
    graph_slots: Vec<u32>,
    worklet_host: Option<WorkletHost>,
}

// a media element's sound taken into a context, in place of speakers of its own
#[derive(Clone)]
pub(super) struct Capture {
    id: u32,
    // keeps the node while its element is around, until the context closes
    node: Option<ObjectHandle>,
    render: AudioRender,
    rate: u32,
}

impl Capture {
    fn new(id: u32, node: ObjectHandle, render: AudioRender, rate: u32) -> Self {
        Self {
            id,
            node: Some(node),
            render,
            rate,
        }
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(node) = &self.node {
            tracer.mark_object(node.clone());
        }
    }

    pub(super) fn release(&mut self, context: &AudioRender) {
        if self.render.same(context) {
            self.node = None;
        }
    }
}

struct Captured(Capture);

impl AudioOutput for Captured {
    fn sample_rate(&self) -> u32 {
        self.0.rate
    }
}

impl Drop for Captured {
    fn drop(&mut self) {
        self.0.render.detach(self.0.id);
    }
}

struct NodeState {
    context: u32,
    kind: NodeKind,
    // the nodes this one feeds, kept alive by the connection as in a browser
    outputs: Vec<(u32, ObjectHandle)>,
}

struct BiquadNodeState {
    filter_type: BiquadFilterType,
    frequency: ObjectHandle,
    detune: ObjectHandle,
    q: ObjectHandle,
    gain: ObjectHandle,
}

struct CompressorNodeState {
    threshold: ObjectHandle,
    knee: ObjectHandle,
    ratio: ObjectHandle,
    attack: ObjectHandle,
    release: ObjectHandle,
}

struct DelayNodeState {
    max_delay_secs: f32,
    delay_time: ObjectHandle,
}

struct PannerNodeState {
    pan: ObjectHandle,
}

struct AnalyserNodeState {
    tap: Arc<Mutex<AnalyserTap>>,
    min_db: f32,
    max_db: f32,
    smoothing: f32,
}

struct ConvolverNodeState {
    buffer: Option<ObjectHandle>,
    ir_channels: Option<Vec<Vec<f32>>>,
    ir_sample_rate: u32,
    normalize: bool,
    dirty: bool,
}

struct WaveShaperNodeState {
    curve_view: Option<TypedArrayHandle>,
    curve: Option<Vec<f32>>,
    oversample: WaveShaperOversample,
    dirty: bool,
}

struct WorkletNodeState {
    processor_id: u64,
    handle: JsWorkletHandle,
    params_map: ObjectHandle,
    param_entries: Vec<(String, ObjectHandle)>,
    param_shared: Arc<Mutex<Vec<(String, f32)>>>,
    port: ObjectHandle,
    port_id: u32,
}

enum NodeKind {
    Destination,
    Gain(ObjectHandle),
    Source(SourceState),
    Biquad(BiquadNodeState),
    Compressor(CompressorNodeState),
    Delay(DelayNodeState),
    Panner(PannerNodeState),
    SpatialPanner(SpatialPannerNodeState),
    Analyser(AnalyserNodeState),
    Convolver(ConvolverNodeState),
    WaveShaper(WaveShaperNodeState),
    MediaStreamDestination(ObjectHandle),
    MediaElement(ElementHandle),
    Worklet(WorkletNodeState),
}

struct SourceState {
    buffer: Option<ObjectHandle>,
    // once set to a buffer, a source never takes another
    had_buffer: bool,
    rate: ObjectHandle,
    detune: ObjectHandle,
    looped: bool,
    loop_start: f64,
    loop_end: f64,
    // when, offset and duration from start(), in seconds
    start: Option<(f64, f64, Option<f64>)>,
    stop: Option<f64>,
    playing: bool,
}

struct ParamState {
    value: f32,
    default: f32,
    min: f32,
    max: f32,
    context: u32,
}

// the samples are the buffer's own; a channel's Float32Array exists only while script holds it
struct BufferState {
    rate: f32,
    length: usize,
    channels: Vec<Arc<[f32]>>,
    views: Vec<Option<TypedArrayHandle>>,
}

impl AudioObject {
    fn class(&self) -> AudioClass {
        match self {
            Self::Context(_) => AudioClass::Context,
            Self::Listener(_) => AudioClass::Listener,
            Self::Node(node) => match node.kind {
                NodeKind::Destination => AudioClass::Destination,
                NodeKind::Gain(_) => AudioClass::Gain,
                NodeKind::Source(_) => AudioClass::BufferSource,
                NodeKind::Biquad(_) => AudioClass::BiquadFilter,
                NodeKind::Compressor(_) => AudioClass::DynamicsCompressor,
                NodeKind::Delay(_) => AudioClass::Delay,
                NodeKind::Panner(_) => AudioClass::StereoPanner,
                NodeKind::SpatialPanner(_) => AudioClass::Panner,
                NodeKind::Analyser(_) => AudioClass::Analyser,
                NodeKind::Convolver(_) => AudioClass::Convolver,
                NodeKind::WaveShaper(_) => AudioClass::WaveShaper,
                NodeKind::MediaStreamDestination(_) => AudioClass::MediaStreamDestination,
                NodeKind::MediaElement(_) => AudioClass::MediaElementSource,
                NodeKind::Worklet(_) => AudioClass::WorkletNode,
            },
            Self::Worklet(_) => AudioClass::Worklet,
            Self::WorkletPort(_) => AudioClass::WorkletPort,
            Self::Param(_) => AudioClass::Param,
            Self::ParamMap(_) => AudioClass::ParamMap,
            Self::Buffer(_) => AudioClass::Buffer,
        }
    }
}

impl BufferState {
    fn new(rate: f32, channels: Vec<Vec<f32>>) -> Self {
        Self {
            rate,
            length: channels.first().map_or(0, Vec::len),
            views: vec![None; channels.len()],
            channels: channels.into_iter().map(Arc::from).collect(),
        }
    }

    // takes what script wrote through the channel's view
    fn sync(&mut self, channel: usize) {
        let Some(view) = &self.views[channel] else {
            return;
        };
        let view = view.borrow();
        let bytes = view.buffer.borrow();
        let Some(bytes) = bytes.slice(super::typed::byte_range(&view)) else {
            return;
        };
        let samples = &self.channels[channel];
        if bytes.len() != samples.len() * 4
            || samples
                .iter()
                .zip(bytes.as_chunks::<4>().0)
                .all(|(sample, bytes)| sample.to_le_bytes() == *bytes)
        {
            return;
        }
        self.channels[channel] = read_floats(&bytes).into();
    }

    fn view(&mut self, channel: usize) -> TypedArrayHandle {
        if let Some(view) = &self.views[channel] {
            return view.clone();
        }
        let bytes: Vec<u8> = self.channels[channel]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let end = bytes.len();
        let Value::TypedArray(view) = typed::new_typed(
            ElementKind::Float32,
            Rc::new(RefCell::new(bytes.into())),
            0,
            end,
        ) else {
            unreachable!("new_typed makes typed arrays")
        };
        self.views[channel] = Some(view.clone());
        view
    }
}

impl AudioState {
    fn get(&self, id: u32) -> Option<&AudioObject> {
        self.objects.get(&id)
    }

    fn context(&mut self, id: u32) -> &mut ContextState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Context(context)) => context,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn node(&mut self, id: u32) -> &mut NodeState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Node(node)) => node,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn listener(&mut self, id: u32) -> &mut ListenerState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Listener(listener)) => listener,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn source(&mut self, id: u32) -> &mut SourceState {
        match &mut self.node(id).kind {
            NodeKind::Source(source) => source,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn param(&mut self, id: u32) -> &mut ParamState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Param(param)) => param,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn buffer(&mut self, id: u32) -> &mut BufferState {
        match self.objects.get_mut(&id) {
            Some(AudioObject::Buffer(buffer)) => buffer,
            _ => unreachable!("checked against the member's interface"),
        }
    }

    fn param_value(&self, param: &ObjectHandle) -> f32 {
        match object_id(param).and_then(|id| self.get(id)) {
            Some(AudioObject::Param(param)) => param.value,
            _ => 0.0,
        }
    }

    fn set_param_raw(&mut self, param: &ObjectHandle, value: f32) {
        if let Some(id) = object_id(param)
            && let Some(AudioObject::Param(state)) = self.objects.get_mut(&id)
        {
            state.value = value.clamp(state.min, state.max);
        }
    }

    fn biquad_params(&self, node_id: u32) -> Option<BiquadParams> {
        let Some(AudioObject::Node(NodeState {
            kind: NodeKind::Biquad(bq),
            ..
        })) = self.get(node_id)
        else {
            return None;
        };
        Some(BiquadParams {
            filter_type: bq.filter_type,
            frequency: self.param_value(&bq.frequency),
            q: self.param_value(&bq.q),
            gain_db: self.param_value(&bq.gain),
            detune_cents: self.param_value(&bq.detune),
        })
    }

    fn compressor_params(&self, node_id: u32) -> Option<DynamicsCompressorParams> {
        let Some(AudioObject::Node(NodeState {
            kind: NodeKind::Compressor(c),
            ..
        })) = self.get(node_id)
        else {
            return None;
        };
        Some(DynamicsCompressorParams {
            threshold_db: self.param_value(&c.threshold),
            knee_db: self.param_value(&c.knee),
            ratio: self.param_value(&c.ratio),
            attack_secs: self.param_value(&c.attack),
            release_secs: self.param_value(&c.release),
        })
    }

    fn listener_snapshot(&self, context_id: u32) -> SpatialSnapshot {
        let Some(AudioObject::Context(ctx)) = self.get(context_id) else {
            return SpatialParams::default().listener;
        };
        let Some(listener_id) = object_id(&ctx.listener) else {
            return SpatialParams::default().listener;
        };
        let Some(AudioObject::Listener(l)) = self.get(listener_id) else {
            return SpatialParams::default().listener;
        };
        SpatialSnapshot {
            pos: [
                f64::from(self.param_value(&l.position_x)),
                f64::from(self.param_value(&l.position_y)),
                f64::from(self.param_value(&l.position_z)),
            ],
            fwd: [
                f64::from(self.param_value(&l.forward_x)),
                f64::from(self.param_value(&l.forward_y)),
                f64::from(self.param_value(&l.forward_z)),
            ],
            up: [
                f64::from(self.param_value(&l.up_x)),
                f64::from(self.param_value(&l.up_y)),
                f64::from(self.param_value(&l.up_z)),
            ],
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn refresh_spatial_panners(&self, active_order: &[u32], listener: SpatialSnapshot) {
        for &node_id in active_order {
            let Some(AudioObject::Node(NodeState {
                kind: NodeKind::SpatialPanner(sp),
                ..
            })) = self.get(node_id)
            else {
                continue;
            };
            let next = SpatialParams {
                hrtf: sp.panning_model == "HRTF",
                distance_model: sp.distance_model,
                ref_distance: sp.ref_distance,
                max_distance: sp.max_distance,
                rolloff_factor: sp.rolloff_factor,
                cone_inner_angle: sp.cone_inner_angle,
                cone_outer_angle: sp.cone_outer_angle,
                cone_outer_gain: sp.cone_outer_gain,
                pos: [
                    f64::from(self.param_value(&sp.position_x)),
                    f64::from(self.param_value(&sp.position_y)),
                    f64::from(self.param_value(&sp.position_z)),
                ],
                orient: [
                    f64::from(self.param_value(&sp.orientation_x)),
                    f64::from(self.param_value(&sp.orientation_y)),
                    f64::from(self.param_value(&sp.orientation_z)),
                ],
                listener,
            };
            *sp.shared.lock().unwrap_or_else(PoisonError::into_inner) = next;
        }
    }

    // where a node's output goes: graph nodes by slot or the speakers, with the gains on the way
    fn routes(&self, node: u32, slots: &[u32]) -> Vec<Route> {
        let mut found = Vec::new();
        self.follow_outputs(node, 1.0, slots, 0, &mut found);
        // a cycle's way back is cut, since nodes only feed the ones after them
        let own = slots.iter().position(|&slot| slot == node);
        found
            .into_iter()
            .filter(|&(target, _)| target.is_none() || target > own)
            .map(|(target, gain)| Route::new(target, gain))
            .collect()
    }

    fn follow_outputs(
        &self,
        node: u32,
        gain: f32,
        slots: &[u32],
        depth: usize,
        found: &mut Vec<(Option<usize>, f32)>,
    ) {
        let Some(AudioObject::Node(state)) = self.get(node) else {
            return;
        };
        if depth == 64 {
            return;
        }
        for &(output, _) in &state.outputs {
            let Some(AudioObject::Node(next)) = self.get(output) else {
                continue;
            };
            let target = match &next.kind {
                NodeKind::Gain(param) => {
                    let gain = gain * self.param_value(param);
                    self.follow_outputs(output, gain, slots, depth + 1, found);
                    continue;
                }
                NodeKind::Destination | NodeKind::MediaStreamDestination(_) => None,
                _ => match slots.iter().position(|&slot| slot == output) {
                    Some(slot) => Some(slot),
                    None => continue,
                },
            };
            match found.iter_mut().find(|(known, _)| *known == target) {
                Some((_, sum)) => *sum += gain,
                None => found.push((target, gain)),
            }
        }
    }

    // whether anything hears a node, an analyser on a side path included
    fn is_heard(&self, node: u32, depth: usize) -> bool {
        if depth >= 64 {
            return false;
        }
        let Some(AudioObject::Node(state)) = self.get(node) else {
            return false;
        };
        if matches!(
            state.kind,
            NodeKind::Destination | NodeKind::MediaStreamDestination(_) | NodeKind::Analyser(_)
        ) {
            return true;
        }
        state
            .outputs
            .iter()
            .any(|(out, _)| self.is_heard(*out, depth + 1))
    }

    fn collect_active_dsp_order(&self, context: u32) -> Vec<u32> {
        let mut active_set: Vec<u32> = self
            .objects
            .iter()
            .filter_map(|(&id, object)| match object {
                AudioObject::Node(node) if node.context == context => match node.kind {
                    NodeKind::Destination
                    | NodeKind::MediaStreamDestination(_)
                    | NodeKind::MediaElement(_)
                    | NodeKind::Source(_)
                    | NodeKind::Gain(_) => None,
                    _ => self.is_heard(id, 0).then_some(id),
                },
                _ => None,
            })
            .collect();
        active_set.sort_unstable();
        // topological sort of active_set following output edges
        let mut post: Vec<u32> = Vec::new();
        let mut state: HashMap<u32, u8> = HashMap::default();
        fn dfs(
            audio: &AudioState,
            id: u32,
            active: &[u32],
            state: &mut HashMap<u32, u8>,
            post: &mut Vec<u32>,
        ) {
            if state.get(&id).copied().unwrap_or(0) != 0 {
                return;
            }
            state.insert(id, 1);
            if let Some(AudioObject::Node(n)) = audio.get(id) {
                for &(out, _) in &n.outputs {
                    dfs(audio, out, active, state, post);
                }
            }
            state.insert(id, 2);
            if active.contains(&id) {
                post.push(id);
            }
        }
        for &id in &active_set {
            dfs(self, id, &active_set, &mut state, &mut post);
        }
        post.reverse();
        post
    }

    // a playing source's speed in buffer frames per context frame and its looped stretch
    fn voice_shape(&self, source: u32, rate: u32) -> Option<(f64, Option<(f64, f64)>)> {
        let Some(AudioObject::Node(NodeState {
            kind: NodeKind::Source(source),
            ..
        })) = self.get(source)
        else {
            return None;
        };
        let buffer = object_id(source.buffer.as_ref()?)?;
        let Some(AudioObject::Buffer(buffer)) = self.get(buffer) else {
            return None;
        };
        let buffer_rate = f64::from(buffer.rate);
        let detune_factor = 2.0_f64.powf(f64::from(self.param_value(&source.detune)) / 1200.0);
        let step = f64::from(self.param_value(&source.rate)) * detune_factor * buffer_rate
            / f64::from(rate);
        let duration = buffer.length as f64 / buffer_rate;
        let looped = source.looped.then(|| {
            let start = if (0.0..duration).contains(&source.loop_start) {
                source.loop_start
            } else {
                0.0
            };
            let end = if source.loop_end > 0.0 && source.loop_end <= duration {
                source.loop_end
            } else {
                duration
            };
            if start < end {
                (start * buffer_rate, end * buffer_rate)
            } else {
                (0.0, buffer.length as f64)
            }
        });
        Some((step, looped))
    }

    pub(super) fn open(&self, rate: Option<u32>, render: &AudioRender) -> Box<dyn AudioOutput> {
        self.device
            .as_ref()
            .and_then(|device| device.open(rate, render.clone()).ok())
            .unwrap_or_else(|| Box::new(Clock::start(rate.unwrap_or(48_000), render.clone())))
    }

    // a media element's way out: the node that captured it or the speakers
    pub(super) fn open_media(
        &self,
        capture: Option<Capture>,
        rate: u32,
        render: &AudioRender,
    ) -> Box<dyn AudioOutput> {
        let Some(capture) = capture else {
            return self.open(Some(rate), render);
        };
        let sends = self.source_routes(capture.id);
        capture.render.attach(capture.id, render.clone(), sends);
        Box::new(Captured(capture))
    }

    fn source_routes(&self, id: u32) -> Vec<Route> {
        let Some(AudioObject::Node(node)) = self.get(id) else {
            return Vec::new();
        };
        match self.get(node.context) {
            Some(AudioObject::Context(context)) => self.routes(id, &context.graph_slots),
            _ => Vec::new(),
        }
    }

    pub(super) fn set_host_muted(&mut self, muted: bool) {
        self.muted = muted;
        for object in self.objects.values() {
            if let AudioObject::Context(ctx) = object {
                ctx.render.set_muted(muted);
            }
        }
    }

    pub(super) fn is_playing_audio(&self) -> bool {
        self.objects.values().any(|object| {
            matches!(
                object,
                AudioObject::Context(ctx)
                    if ctx.state == "running"
                        && (!ctx.playing.is_empty() || ctx.worklet_host.is_some())
            )
        })
    }
}

fn parse_biquad_type(name: &str) -> Option<BiquadFilterType> {
    Some(match name {
        "lowpass" => BiquadFilterType::Lowpass,
        "highpass" => BiquadFilterType::Highpass,
        "bandpass" => BiquadFilterType::Bandpass,
        "lowshelf" => BiquadFilterType::Lowshelf,
        "highshelf" => BiquadFilterType::Highshelf,
        "peaking" => BiquadFilterType::Peaking,
        "notch" => BiquadFilterType::Notch,
        "allpass" => BiquadFilterType::Allpass,
        _ => return None,
    })
}

fn biquad_type_name(kind: BiquadFilterType) -> &'static str {
    match kind {
        BiquadFilterType::Lowpass => "lowpass",
        BiquadFilterType::Highpass => "highpass",
        BiquadFilterType::Bandpass => "bandpass",
        BiquadFilterType::Lowshelf => "lowshelf",
        BiquadFilterType::Highshelf => "highshelf",
        BiquadFilterType::Peaking => "peaking",
        BiquadFilterType::Notch => "notch",
        BiquadFilterType::Allpass => "allpass",
    }
}

fn parse_waveshaper_oversample(name: &str) -> Option<WaveShaperOversample> {
    Some(match name {
        "none" => WaveShaperOversample::None,
        "2x" => WaveShaperOversample::X2,
        "4x" => WaveShaperOversample::X4,
        _ => return None,
    })
}

fn waveshaper_oversample_name(kind: WaveShaperOversample) -> &'static str {
    match kind {
        WaveShaperOversample::None => "none",
        WaveShaperOversample::X2 => "2x",
        WaveShaperOversample::X4 => "4x",
    }
}

impl ScriptRuntime {
    pub(crate) fn set_audio(&mut self, device: Option<Rc<dyn AudioDevice>>, waker: Option<Waker>) {
        self.audio.device = device;
        self.audio.waker = waker;
    }

    pub fn set_audio_device(&mut self, device: Option<Rc<dyn AudioDevice>>) {
        self.audio.device = device;
    }

    pub(super) fn call_audio_worklet_port_post(
        &mut self,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(sender) = self.audio.worklet_port_out.clone() else {
            return Ok(Value::Undefined);
        };
        let processor_id = arguments
            .first()
            .and_then(|v| v.number().ok())
            .unwrap_or(0.0) as u64;
        let payload = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        let cloned = clone_payload(&payload, MAX_CLONE_BYTES)?;
        let _ = sender.send(WorkletEvent::PortMessage {
            processor_id,
            message: cloned,
        });
        Ok(Value::Undefined)
    }

    pub(super) fn prune_audio(&mut self) {
        let live = &self.event_targets;
        self.audio.objects.retain(|id, _| live.contains_key(id));
    }

    fn audio_error(&mut self, name: &str, message: &str) -> ScriptError {
        self.throw_value(dom_exception(name, message))
    }

    fn audio_prototype(
        &mut self,
        class: AudioClass,
        new_target: &Value,
    ) -> Result<ObjectHandle, ScriptError> {
        match new_target {
            Value::Object(_) => self.prototype_from_constructor(new_target),
            _ => Ok(self.intrinsics.audio.prototype(class)),
        }
    }

    fn finite(&mut self, value: Value, kind: &str) -> Result<f64, ScriptError> {
        let number = self.coerce_number(value)?;
        if number.is_finite() {
            Ok(number)
        } else {
            Err(self.type_error(format!("The provided {kind} value is non-finite.")))
        }
    }

    fn optional_finite(&mut self, value: Value, default: f64) -> Result<f64, ScriptError> {
        match value {
            Value::Undefined => Ok(default),
            value => self.finite(value, "double"),
        }
    }

    fn new_audio_object(&mut self, class: AudioClass, state: AudioObject) -> ObjectHandle {
        let prototype = self.intrinsics.audio.prototype(class);
        self.new_audio_object_with(prototype, state)
    }

    fn new_audio_object_with(
        &mut self,
        prototype: ObjectHandle,
        state: AudioObject,
    ) -> ObjectHandle {
        let object = self.new_event_target(prototype);
        let id = object_id(&object).expect("event targets have ids");
        self.audio.objects.insert(id, state);
        object
    }

    fn new_param(&mut self, context: u32) -> ObjectHandle {
        self.new_param_with(context, 1.0, f32::MIN, f32::MAX)
    }

    fn new_param_with(&mut self, context: u32, default: f32, min: f32, max: f32) -> ObjectHandle {
        self.new_audio_object(
            AudioClass::Param,
            AudioObject::Param(ParamState {
                value: default,
                default,
                min,
                max,
                context,
            }),
        )
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn new_node(
        &mut self,
        context: u32,
        class: AudioClass,
        prototype: ObjectHandle,
    ) -> ObjectHandle {
        let rate = self.audio.context(context).rate;
        let nyquist = rate as f32 * 0.5;
        let kind = match class {
            AudioClass::Gain => NodeKind::Gain(self.new_param(context)),
            AudioClass::BiquadFilter => NodeKind::Biquad(BiquadNodeState {
                filter_type: BiquadFilterType::Lowpass,
                frequency: self.new_param_with(context, 350.0, 0.0, nyquist),
                detune: self.new_param_with(context, 0.0, -153_600.0, 153_600.0),
                q: self.new_param_with(context, 1.0, f32::MIN, f32::MAX),
                gain: self.new_param_with(context, 0.0, f32::MIN, f32::MAX),
            }),
            AudioClass::DynamicsCompressor => NodeKind::Compressor(CompressorNodeState {
                threshold: self.new_param_with(context, -24.0, -100.0, 0.0),
                knee: self.new_param_with(context, 30.0, 0.0, 40.0),
                ratio: self.new_param_with(context, 12.0, 1.0, 20.0),
                attack: self.new_param_with(context, 0.003, 0.0, 1.0),
                release: self.new_param_with(context, 0.25, 0.0, 1.0),
            }),
            AudioClass::Delay => NodeKind::Delay(DelayNodeState {
                max_delay_secs: 1.0,
                delay_time: self.new_param_with(context, 0.0, 0.0, 1.0),
            }),
            AudioClass::StereoPanner => NodeKind::Panner(PannerNodeState {
                pan: self.new_param_with(context, 0.0, -1.0, 1.0),
            }),
            AudioClass::Panner => NodeKind::SpatialPanner(SpatialPannerNodeState {
                panning_model: "equalpower",
                distance_model: "inverse",
                ref_distance: 1.0,
                max_distance: 10_000.0,
                rolloff_factor: 1.0,
                cone_inner_angle: 360.0,
                cone_outer_angle: 360.0,
                cone_outer_gain: 0.0,
                position_x: self.new_param_with(context, 0.0, f32::MIN, f32::MAX),
                position_y: self.new_param_with(context, 0.0, f32::MIN, f32::MAX),
                position_z: self.new_param_with(context, 0.0, f32::MIN, f32::MAX),
                orientation_x: self.new_param_with(context, 1.0, f32::MIN, f32::MAX),
                orientation_y: self.new_param_with(context, 0.0, f32::MIN, f32::MAX),
                orientation_z: self.new_param_with(context, 0.0, f32::MIN, f32::MAX),
                shared: Arc::new(Mutex::new(SpatialParams::default())),
            }),
            AudioClass::Analyser => NodeKind::Analyser(AnalyserNodeState {
                tap: Arc::new(Mutex::new(AnalyserTap::new(2048))),
                min_db: -100.0,
                max_db: -30.0,
                smoothing: 0.8,
            }),
            AudioClass::Convolver => NodeKind::Convolver(ConvolverNodeState {
                buffer: None,
                ir_channels: None,
                ir_sample_rate: rate,
                normalize: true,
                dirty: false,
            }),
            AudioClass::WaveShaper => NodeKind::WaveShaper(WaveShaperNodeState {
                curve_view: None,
                curve: None,
                oversample: WaveShaperOversample::None,
                dirty: false,
            }),
            _ => NodeKind::Source(SourceState {
                buffer: None,
                had_buffer: false,
                rate: self.new_param(context),
                detune: self.new_param_with(context, 0.0, -153_600.0, 153_600.0),
                looped: false,
                loop_start: 0.0,
                loop_end: 0.0,
                start: None,
                stop: None,
                playing: false,
            }),
        };
        self.new_audio_object_with(
            prototype,
            AudioObject::Node(NodeState {
                context,
                kind,
                outputs: Vec::new(),
            }),
        )
    }

    fn new_delay_node(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        max_delay_secs: f64,
    ) -> Result<ObjectHandle, ScriptError> {
        if !max_delay_secs.is_finite() || max_delay_secs <= 0.0 || max_delay_secs >= 180.0 {
            return Err(self.audio_error(
                "NotSupportedError",
                &format!(
                    "The max delay time provided ({max_delay_secs}) is outside the range (0, 180)."
                ),
            ));
        }
        let max_f = max_delay_secs as f32;
        let delay_time = self.new_param_with(context, 0.0, 0.0, max_f);
        Ok(self.new_audio_object_with(
            prototype,
            AudioObject::Node(NodeState {
                context,
                kind: NodeKind::Delay(DelayNodeState {
                    max_delay_secs: max_f,
                    delay_time,
                }),
                outputs: Vec::new(),
            }),
        ))
    }

    fn new_buffer(
        &mut self,
        prototype: ObjectHandle,
        channels: u32,
        length: u32,
        rate: f64,
    ) -> Result<Value, ScriptError> {
        if !(1..=32).contains(&channels) {
            return Err(self.audio_error(
                "NotSupportedError",
                &format!(
                    "The number of channels provided ({channels}) is outside the range [1, 32]."
                ),
            ));
        }
        if length == 0 {
            return Err(self.audio_error(
                "NotSupportedError",
                "The number of frames provided (0) is less than or equal to the minimum bound (0).",
            ));
        }
        self.check_rate(rate)?;
        let channels = vec![vec![0.0; length as usize]; channels as usize];
        let state = AudioObject::Buffer(BufferState::new(rate as f32, channels));
        Ok(Value::Object(self.new_audio_object_with(prototype, state)))
    }

    fn check_rate(&mut self, rate: f64) -> Result<(), ScriptError> {
        if (3000.0..=768_000.0).contains(&rate) {
            return Ok(());
        }
        Err(self.audio_error(
            "NotSupportedError",
            &format!("The sample rate provided ({rate}) is outside the range [3000, 768000]."),
        ))
    }

    fn option(&mut self, options: &Value, key: &str) -> Result<Value, ScriptError> {
        match options {
            Value::Undefined | Value::Null => Ok(Value::Undefined),
            options => self.get_property(options, key),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_worklet_node(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        name: String,
        options: Value,
    ) -> Result<Value, ScriptError> {
        let (tx, event_tx, stop, descs, processor_id) = {
            let ctx = self.audio.context(context);
            let Some(host) = ctx.worklet_host.as_mut() else {
                return Err(self.audio_error(
                    "InvalidStateError",
                    &format!("AudioWorkletProcessor '{name}' is not registered."),
                ));
            };
            let Some(descs) = host.registered.get(&name).cloned() else {
                return Err(self.audio_error(
                    "InvalidStateError",
                    &format!("AudioWorkletProcessor '{name}' is not registered."),
                ));
            };
            let id = host.next_processor_id;
            host.next_processor_id += 1;
            (
                host.tx.clone(),
                host.event_tx.clone(),
                host.stop.clone(),
                descs,
                id,
            )
        };
        let cloned_opts = if matches!(options, Value::Undefined | Value::Null) {
            CloneValue::Object(Vec::new())
        } else {
            clone_payload(&options, MAX_CLONE_BYTES)?
        };
        let (reply_tx, reply_rx) = channel();
        tx.send(WorkletCommand::CreateProcessor {
            id: processor_id,
            name: name.clone(),
            options: cloned_opts,
            reply: reply_tx,
        })
        .map_err(|_| self.audio_error("InvalidStateError", "AudioWorklet thread is unavailable"))?;
        match reply_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => return Err(self.audio_error("InvalidStateError", &msg)),
            Err(_) => {
                return Err(self.audio_error(
                    "InvalidStateError",
                    "AudioWorklet processor creation failed",
                ));
            }
        }
        let param_data = self.option(&options, "parameterData")?;
        let mut param_entries = Vec::with_capacity(descs.len());
        let mut shared_vals = Vec::with_capacity(descs.len());
        for desc in descs {
            let mut val = desc.default_value;
            if !is_primitive(&param_data)
                && let Ok(v) = self.get_property(&param_data, &desc.name)
                && !matches!(v, Value::Undefined)
            {
                let n = self.finite(v, "float")? as f32;
                val = n.clamp(desc.min_value, desc.max_value);
            }
            let param_obj = self.new_param_with(context, val, desc.min_value, desc.max_value);
            shared_vals.push((desc.name.clone(), val));
            param_entries.push((desc.name, param_obj));
        }
        let param_shared = Arc::new(Mutex::new(shared_vals));
        let params_map = self.new_audio_object(
            AudioClass::ParamMap,
            AudioObject::ParamMap(ParamMapState {
                entries: param_entries.clone(),
            }),
        );
        let port = self.new_audio_object(
            AudioClass::WorkletPort,
            AudioObject::WorkletPort(WorkletPortState {
                context,
                processor_id,
                closed: false,
            }),
        );
        let port_id = object_id(&port).expect("worklet port is an event target");
        let object = self.new_event_target(prototype);
        let node_id = object_id(&object).expect("worklet node is an event target");
        let handle = JsWorkletHandle {
            tx,
            id: processor_id,
            node_id,
            param_shared: param_shared.clone(),
            events: event_tx,
            active: Arc::new(AtomicBool::new(true)),
            stop,
        };
        self.audio.objects.insert(
            node_id,
            AudioObject::Node(NodeState {
                context,
                kind: NodeKind::Worklet(WorkletNodeState {
                    processor_id,
                    handle,
                    params_map,
                    param_entries,
                    param_shared,
                    port,
                    port_id,
                }),
                outputs: Vec::new(),
            }),
        );
        Ok(Value::Object(object))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn construct_audio(
        &mut self,
        class: AudioClass,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let prototype = self.audio_prototype(class, &new_target)?;
        match class {
            AudioClass::Context => self.construct_context(prototype, argument(0)),
            AudioClass::Buffer => {
                let options = argument(0);
                let channels = match self.option(&options, "numberOfChannels")? {
                    Value::Undefined => 1,
                    value => to_u32(self.coerce_number(value)?),
                };
                let required =
                    |runtime: &mut Self, key: &str| match runtime.option(&options, key)? {
                        Value::Undefined => Err(runtime.type_error(format!(
                            "Failed to construct 'AudioBuffer': required member {key} is undefined."
                        ))),
                        value => runtime.coerce_number(value),
                    };
                let length = to_u32(required(self, "length")?);
                let rate = required(self, "sampleRate")?;
                self.new_buffer(prototype, channels, length, rate)
            }
            AudioClass::Gain
            | AudioClass::BufferSource
            | AudioClass::BiquadFilter
            | AudioClass::DynamicsCompressor
            | AudioClass::Delay
            | AudioClass::StereoPanner
            | AudioClass::Panner
            | AudioClass::Analyser
            | AudioClass::Convolver
            | AudioClass::WaveShaper => {
                let context = audio_id(&argument(0)).filter(|id| {
                    self.audio
                        .get(*id)
                        .is_some_and(|object| inherits(object.class(), AudioClass::BaseContext))
                });
                let Some(context) = context else {
                    return Err(self.type_error(format!(
                        "Failed to construct '{}': parameter 1 is not of type 'BaseAudioContext'.",
                        class_name(class)
                    )));
                };
                let options = argument(1);
                let node_obj = if class == AudioClass::Delay {
                    let max_delay = match self.option(&options, "maxDelayTime")? {
                        Value::Undefined => 1.0,
                        value => self.finite(value, "double")?,
                    };
                    self.new_delay_node(context, prototype, max_delay)?
                } else {
                    self.new_node(context, class, prototype)
                };
                let node = Value::Object(node_obj);
                if class == AudioClass::Convolver {
                    let disable_norm = self.option(&options, "disableNormalization")?;
                    if !matches!(disable_norm, Value::Undefined) {
                        self.call_audio(
                            AudioMember::SetConvolverNormalize,
                            node.clone(),
                            vec![Value::Bool(!disable_norm.truthy())],
                        )?;
                    }
                    let buf = self.option(&options, "buffer")?;
                    if !matches!(buf, Value::Undefined) {
                        self.call_audio(AudioMember::SetConvolverBuffer, node.clone(), vec![buf])?;
                    }
                    return Ok(node);
                }
                let settings: &[(&str, AudioMember, bool)] = match class {
                    AudioClass::Gain => &[("gain", AudioMember::Gain, true)],
                    AudioClass::BufferSource => &[
                        ("playbackRate", AudioMember::PlaybackRate, true),
                        ("detune", AudioMember::SourceDetune, true),
                        ("buffer", AudioMember::SetBuffer, false),
                        ("loop", AudioMember::SetLoop, false),
                        ("loopStart", AudioMember::SetLoopStart, false),
                        ("loopEnd", AudioMember::SetLoopEnd, false),
                    ],
                    AudioClass::BiquadFilter => &[
                        ("type", AudioMember::SetBiquadType, false),
                        ("frequency", AudioMember::BiquadFrequency, true),
                        ("detune", AudioMember::BiquadDetune, true),
                        ("Q", AudioMember::BiquadQ, true),
                        ("gain", AudioMember::BiquadGain, true),
                    ],
                    AudioClass::DynamicsCompressor => &[
                        ("threshold", AudioMember::CompressorThreshold, true),
                        ("knee", AudioMember::CompressorKnee, true),
                        ("ratio", AudioMember::CompressorRatio, true),
                        ("attack", AudioMember::CompressorAttack, true),
                        ("release", AudioMember::CompressorRelease, true),
                    ],
                    AudioClass::Delay => &[("delayTime", AudioMember::DelayTime, true)],
                    AudioClass::StereoPanner => &[("pan", AudioMember::PannerPan, true)],
                    AudioClass::Panner => &[
                        ("panningModel", AudioMember::SetSpatialPanningModel, false),
                        ("distanceModel", AudioMember::SetSpatialDistanceModel, false),
                        ("refDistance", AudioMember::SetSpatialRefDistance, false),
                        ("maxDistance", AudioMember::SetSpatialMaxDistance, false),
                        ("rolloffFactor", AudioMember::SetSpatialRolloffFactor, false),
                        (
                            "coneInnerAngle",
                            AudioMember::SetSpatialConeInnerAngle,
                            false,
                        ),
                        (
                            "coneOuterAngle",
                            AudioMember::SetSpatialConeOuterAngle,
                            false,
                        ),
                        ("coneOuterGain", AudioMember::SetSpatialConeOuterGain, false),
                        ("positionX", AudioMember::SpatialPosX, true),
                        ("positionY", AudioMember::SpatialPosY, true),
                        ("positionZ", AudioMember::SpatialPosZ, true),
                        ("orientationX", AudioMember::SpatialOrientX, true),
                        ("orientationY", AudioMember::SpatialOrientY, true),
                        ("orientationZ", AudioMember::SpatialOrientZ, true),
                    ],
                    AudioClass::Analyser => &[
                        ("fftSize", AudioMember::SetAnalyserFftSize, false),
                        ("minDecibels", AudioMember::SetAnalyserMinDecibels, false),
                        ("maxDecibels", AudioMember::SetAnalyserMaxDecibels, false),
                        (
                            "smoothingTimeConstant",
                            AudioMember::SetAnalyserSmoothing,
                            false,
                        ),
                    ],
                    AudioClass::WaveShaper => &[
                        ("oversample", AudioMember::SetWaveShaperOversample, false),
                        ("curve", AudioMember::SetWaveShaperCurve, false),
                    ],
                    _ => &[],
                };
                for &(key, member, is_param) in settings {
                    let value = self.option(&options, key)?;
                    if matches!(value, Value::Undefined) {
                        continue;
                    }
                    if is_param {
                        let param = self.call_audio(member, node.clone(), Vec::new())?;
                        self.call_audio(AudioMember::SetParamValue, param, vec![value])?;
                    } else {
                        self.call_audio(member, node.clone(), vec![value])?;
                    }
                }
                Ok(node)
            }
            AudioClass::MediaStreamDestination => {
                let context = audio_id(&argument(0)).filter(|id| {
                    self.audio
                        .get(*id)
                        .is_some_and(|object| inherits(object.class(), AudioClass::Context))
                });
                let Some(context) = context else {
                    return Err(self.type_error(
                        "Failed to construct 'MediaStreamAudioDestinationNode': parameter 1 is not of type 'AudioContext'.",
                    ));
                };
                Ok(Value::Object(
                    self.new_media_stream_destination_node(context, prototype),
                ))
            }
            AudioClass::MediaElementSource => {
                let context = audio_id(&argument(0)).filter(|id| {
                    self.audio
                        .get(*id)
                        .is_some_and(|object| inherits(object.class(), AudioClass::Context))
                });
                let Some(context) = context else {
                    return Err(self.type_error(
                        "Failed to construct 'MediaElementAudioSourceNode': parameter 1 is not of type 'AudioContext'.",
                    ));
                };
                let element = self.option(&argument(1), "mediaElement")?;
                self.new_media_element_source(context, prototype, element)
            }
            AudioClass::WorkletNode => {
                let context = audio_id(&argument(0)).filter(|id| {
                    self.audio
                        .get(*id)
                        .is_some_and(|object| inherits(object.class(), AudioClass::BaseContext))
                });
                let Some(context) = context else {
                    return Err(self.type_error(
                        "Failed to construct 'AudioWorkletNode': parameter 1 is not of type 'BaseAudioContext'.",
                    ));
                };
                let name_val = argument(1);
                if matches!(name_val, Value::Undefined) {
                    return Err(self.type_error(
                        "Failed to construct 'AudioWorkletNode': 2 arguments required, but only 1 present.",
                    ));
                }
                let name = self.coerce_string(name_val)?;
                self.construct_worklet_node(context, prototype, name, argument(2))
            }
            _ => Err(self.type_error("Illegal constructor")),
        }
    }

    fn construct_context(
        &mut self,
        prototype: ObjectHandle,
        options: Value,
    ) -> Result<Value, ScriptError> {
        let rate = match self.option(&options, "sampleRate")? {
            Value::Undefined => None,
            value => Some(self.finite(value, "float")?),
        };
        if let Some(rate) = rate {
            self.check_rate(rate)?;
        }
        let object = self.new_event_target(prototype);
        let id = object_id(&object).expect("event targets have ids");
        let destination = self.new_audio_object(
            AudioClass::Destination,
            AudioObject::Node(NodeState {
                context: id,
                kind: NodeKind::Destination,
                outputs: Vec::new(),
            }),
        );
        let worklet = self.new_audio_object(AudioClass::Worklet, AudioObject::Worklet(id));
        let listener_state = ListenerState {
            context: id,
            position_x: self.new_param_with(id, 0.0, f32::MIN, f32::MAX),
            position_y: self.new_param_with(id, 0.0, f32::MIN, f32::MAX),
            position_z: self.new_param_with(id, 0.0, f32::MIN, f32::MAX),
            forward_x: self.new_param_with(id, 0.0, f32::MIN, f32::MAX),
            forward_y: self.new_param_with(id, 0.0, f32::MIN, f32::MAX),
            forward_z: self.new_param_with(id, -1.0, f32::MIN, f32::MAX),
            up_x: self.new_param_with(id, 0.0, f32::MIN, f32::MAX),
            up_y: self.new_param_with(id, 1.0, f32::MIN, f32::MAX),
            up_z: self.new_param_with(id, 0.0, f32::MIN, f32::MAX),
        };
        let listener =
            self.new_audio_object(AudioClass::Listener, AudioObject::Listener(listener_state));
        let render = AudioRender::default();
        render.set_waker(self.audio.waker.clone());
        render.set_muted(self.audio.muted);
        let output = self.audio.open(rate.map(|rate| rate as u32), &render);
        let actual_rate = output.sample_rate();
        render.set_sample_rate(actual_rate);
        render.set_running(true);
        self.audio.objects.insert(
            id,
            AudioObject::Context(ContextState {
                rate: actual_rate,
                render,
                output: Some(output),
                state: "running",
                destination,
                worklet,
                listener,
                playing: Vec::new(),
                graph: Arc::new(Mutex::new(AudioGraph::new())),
                graph_slots: Vec::new(),
                worklet_host: None,
            }),
        );
        // a context plays until it is closed, whether or not script still holds it
        self.held_targets.insert(id, object.clone());
        Ok(Value::Object(object))
    }

    pub(super) fn deliver_audio_state(&mut self, id: u32) -> Result<Value, ScriptError> {
        let event = self.new_event(
            "Event",
            "statechange".to_string(),
            false,
            false,
            false,
            true,
        );
        self.dispatch(&event, events::ListenerTarget::Object(id))?;
        Ok(Value::Undefined)
    }

    fn change_context(&mut self, id: u32, member: AudioMember) -> Value {
        let (verb, next) = match member {
            AudioMember::Resume => ("resume", "running"),
            AudioMember::Suspend => ("suspend", "suspended"),
            _ => ("close", "closed"),
        };
        let current = self.audio.context(id).state;
        if current == "closed" {
            let error = dom_exception(
                "InvalidStateError",
                &format!("Cannot {verb} a closed AudioContext."),
            );
            return Value::Promise(self.rejected_promise_value(error));
        }
        if current != next {
            let rate = self.audio.context(id).rate;
            let render = self.audio.context(id).render.clone();
            let output = match next {
                "running" => Some(self.audio.open(Some(rate), &render)),
                _ => None,
            };
            if next == "closed" {
                self.release_captures(&render);
            }
            let context = self.audio.context(id);
            context.output = output;
            context.state = next;
            render.set_running(next == "running");
            if next == "closed" {
                render.silence();
                render.set_graph(None);
                context.graph_slots.clear();
                context.worklet_host = None;
                for source in std::mem::take(&mut context.playing) {
                    if let Some(AudioObject::Node(NodeState {
                        kind: NodeKind::Source(source),
                        ..
                    })) = self.audio.objects.get_mut(&source)
                    {
                        source.playing = false;
                    }
                    self.held_targets.remove(&source);
                }
                self.held_targets.remove(&id);
            }
            self.schedule_native_task(Native::AudioStateChange(id));
        }
        Value::Promise(self.fulfilled_promise(Value::Undefined))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn sync_audio_graph(&mut self, context: u32) {
        let active_order = self.audio.collect_active_dsp_order(context);
        let listener = self.audio.listener_snapshot(context);
        self.audio.refresh_spatial_panners(&active_order, listener);
        let Some(AudioObject::Context(ctx)) = self.audio.get(context) else {
            return;
        };
        let (render, rate, existing_slots, existing_graph) = (
            ctx.render.clone(),
            ctx.rate,
            ctx.graph_slots.clone(),
            ctx.graph.clone(),
        );
        if active_order.is_empty() {
            render.rewire(None, |id| self.audio.routes(id, &[]));
            self.audio.context(context).graph_slots.clear();
            return;
        }
        let routes = active_order
            .iter()
            .map(|&id| self.audio.routes(id, &active_order))
            .collect();
        if existing_slots == active_order {
            let mut graph = existing_graph
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (idx, &node_id) in active_order.iter().enumerate() {
                let Some(slot) = graph.nodes_mut().get_mut(idx) else {
                    continue;
                };
                match (slot, self.audio.get(node_id)) {
                    (AudioGraphNode::Biquad(filter), _) => {
                        if let Some(params) = self.audio.biquad_params(node_id) {
                            filter.set_params(params);
                        }
                    }
                    (AudioGraphNode::DynamicsCompressor(comp), _) => {
                        if let Some(params) = self.audio.compressor_params(node_id) {
                            comp.set_params(params);
                        }
                    }
                    (
                        AudioGraphNode::Delay(delay),
                        Some(AudioObject::Node(NodeState {
                            kind: NodeKind::Delay(d),
                            ..
                        })),
                    ) => {
                        delay.set_delay(self.audio.param_value(&d.delay_time));
                    }
                    (
                        AudioGraphNode::StereoPanner(panner),
                        Some(AudioObject::Node(NodeState {
                            kind: NodeKind::Panner(p),
                            ..
                        })),
                    ) => {
                        panner.set_pan(self.audio.param_value(&p.pan));
                    }
                    (
                        AudioGraphNode::Convolver(conv),
                        Some(AudioObject::Node(NodeState {
                            kind: NodeKind::Convolver(c),
                            ..
                        })),
                    ) if c.dirty => {
                        conv.set_normalize(c.normalize);
                        if let Some(ir) = &c.ir_channels {
                            let _ = conv.set_impulse_response(ir.clone(), c.ir_sample_rate);
                        } else {
                            conv.clear_impulse_response();
                        }
                    }
                    (
                        AudioGraphNode::WaveShaper(ws),
                        Some(AudioObject::Node(NodeState {
                            kind: NodeKind::WaveShaper(s),
                            ..
                        })),
                    ) if s.dirty => {
                        ws.set_oversample(s.oversample);
                        let _ = ws.set_curve(s.curve.clone());
                    }
                    (
                        AudioGraphNode::Worklet(_),
                        Some(AudioObject::Node(NodeState {
                            kind: NodeKind::Worklet(w),
                            ..
                        })),
                    ) => {
                        let vals: Vec<(String, f32)> = w
                            .param_entries
                            .iter()
                            .map(|(n, p)| (n.clone(), self.audio.param_value(p)))
                            .collect();
                        *w.param_shared
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = vals;
                    }
                    _ => {}
                }
            }
            graph.set_sends(routes);
            drop(graph);
            render.rewire(Some(existing_graph), |id| {
                self.audio.routes(id, &active_order)
            });
            for &node_id in &active_order {
                if let Some(AudioObject::Node(n)) = self.audio.objects.get_mut(&node_id) {
                    match &mut n.kind {
                        NodeKind::Convolver(c) => c.dirty = false,
                        NodeKind::WaveShaper(s) => s.dirty = false,
                        _ => {}
                    }
                }
            }
            return;
        }
        // topology changed: build a fresh graph in topological order
        let mut graph = AudioGraph::new();
        for &node_id in &active_order {
            let Some(AudioObject::Node(n)) = self.audio.get(node_id) else {
                continue;
            };
            match &n.kind {
                NodeKind::Biquad(_) => {
                    if let Some(params) = self.audio.biquad_params(node_id) {
                        graph.push_biquad(BiquadFilter::new(params, rate));
                    }
                }
                NodeKind::Compressor(_) => {
                    if let Some(params) = self.audio.compressor_params(node_id) {
                        graph.push_compressor(HostCompressorNode::new(params, rate));
                    }
                }
                NodeKind::Delay(d) => {
                    let delay_secs = self.audio.param_value(&d.delay_time);
                    graph.push_delay(HostDelayNode::new(d.max_delay_secs, delay_secs, rate));
                }
                NodeKind::Panner(p) => {
                    graph.push_panner(HostPannerNode::new(self.audio.param_value(&p.pan)));
                }
                NodeKind::SpatialPanner(sp) => {
                    graph.push_worklet(HostWorkletNode::new(Box::new(SpatialPannerProcessor {
                        shared: sp.shared.clone(),
                    })));
                }
                NodeKind::Analyser(a) => {
                    graph.push_analyser(a.tap.clone());
                }
                NodeKind::Convolver(c) => {
                    let mut conv = HostConvolverNode::new();
                    conv.set_normalize(c.normalize);
                    if let Some(ir) = &c.ir_channels {
                        let _ = conv.set_impulse_response(ir.clone(), c.ir_sample_rate);
                    }
                    graph.push_convolver(conv);
                }
                NodeKind::WaveShaper(s) => {
                    let mut ws = HostWaveShaperNode::new();
                    ws.set_oversample(s.oversample);
                    let _ = ws.set_curve(s.curve.clone());
                    graph.push_wave_shaper(ws);
                }
                NodeKind::Worklet(w) => {
                    let vals: Vec<(String, f32)> = w
                        .param_entries
                        .iter()
                        .map(|(n, p)| (n.clone(), self.audio.param_value(p)))
                        .collect();
                    *w.param_shared
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = vals;
                    graph.push_worklet(HostWorkletNode::new(Box::new(w.handle.clone())));
                }
                NodeKind::Destination
                | NodeKind::MediaStreamDestination(_)
                | NodeKind::MediaElement(_)
                | NodeKind::Gain(_)
                | NodeKind::Source(_) => {}
            }
        }
        for &node_id in &active_order {
            if let Some(AudioObject::Node(n)) = self.audio.objects.get_mut(&node_id) {
                match &mut n.kind {
                    NodeKind::Convolver(c) => c.dirty = false,
                    NodeKind::WaveShaper(s) => s.dirty = false,
                    _ => {}
                }
            }
        }
        graph.set_sends(routes);
        let shared = Arc::new(Mutex::new(graph));
        render.rewire(Some(shared.clone()), |id| {
            self.audio.routes(id, &active_order)
        });
        let ctx = self.audio.context(context);
        ctx.graph = shared;
        ctx.graph_slots = active_order;
    }

    fn refresh_voices(&mut self, context: u32) {
        self.sync_audio_graph(context);
        let Some(AudioObject::Context(state)) = self.audio.get(context) else {
            return;
        };
        let (render, rate) = (state.render.clone(), state.rate);
        for source in state.playing.clone() {
            let Some((step, looped)) = self.audio.voice_shape(source, rate) else {
                continue;
            };
            render.update(source, |voice| {
                voice.step = step;
                voice.looped = looped;
            });
        }
    }

    // hands a started source to the mixer once it has a buffer to play
    fn launch(&mut self, id: u32) {
        let context = self.audio.node(id).context;
        self.sync_audio_graph(context);
        let source = self.audio.source(id);
        let (Some((when, offset, duration)), false, Some(buffer)) =
            (source.start, source.playing, source.buffer.clone())
        else {
            return;
        };
        let stop = source.stop;
        let buffer = object_id(&buffer).expect("buffers are event targets");
        let state = self.audio.buffer(buffer);
        for channel in 0..state.channels.len() {
            state.sync(channel);
        }
        let (channels, buffer_rate, length) =
            (state.channels.clone(), f64::from(state.rate), state.length);
        let context_state = self.audio.context(context);
        if context_state.state == "closed" {
            return;
        }
        let (render, context_rate) = (context_state.render.clone(), context_state.rate);
        let rate = f64::from(context_rate);
        let Some((step, looped)) = self.audio.voice_shape(id, context_rate) else {
            return;
        };
        let start = (when * rate).round() as u64;
        let stop = duration
            .map(|duration| {
                start.saturating_add((duration * buffer_rate / step.abs()).round() as u64)
            })
            .into_iter()
            .chain(stop.map(|stop| (stop * rate).round() as u64))
            .min();
        let sends = self.audio.source_routes(id);
        render.play(Voice {
            id,
            channels,
            start,
            stop,
            position: offset * buffer_rate,
            end: length as f64,
            looped,
            step,
            sends,
        });
        self.audio.source(id).playing = true;
        self.audio.context(context).playing.push(id);
        // a playing source sounds to its end even when script lets go of it
        if let Some(object) = self
            .event_targets
            .get(&id)
            .and_then(super::object::ObjectWeak::upgrade)
        {
            self.held_targets.insert(id, object);
        }
    }

    pub(super) fn pump_audio(&mut self) -> Result<usize, ScriptError> {
        let mut processed = 0;
        let worklet_events: Vec<(u32, WorkletEvent)> = self
            .audio
            .objects
            .iter()
            .filter_map(|(&ctx_id, obj)| match obj {
                AudioObject::Context(ctx) => ctx.worklet_host.as_ref().map(|host| {
                    host.event_rx
                        .try_iter()
                        .map(|ev| (ctx_id, ev))
                        .collect::<Vec<_>>()
                }),
                _ => None,
            })
            .flatten()
            .collect();
        for (ctx_id, ev) in worklet_events {
            processed += 1;
            match ev {
                WorkletEvent::PortMessage {
                    processor_id,
                    message,
                } => {
                    let port_id = self.audio.objects.values().find_map(|obj| match obj {
                        AudioObject::Node(NodeState {
                            context,
                            kind: NodeKind::Worklet(w),
                            ..
                        }) if *context == ctx_id && w.processor_id == processor_id => {
                            Some(w.port_id)
                        }
                        _ => None,
                    });
                    if let Some(port_id) = port_id
                        && let Ok(val) = message.into_value()
                    {
                        let fields = events::HostEventFields {
                            value: Some(val),
                            origin: Some(String::new()),
                            source: Some(Value::Null),
                            ..events::HostEventFields::default()
                        };
                        self.fire(events::ListenerTarget::Object(port_id), "message", fields)?;
                    }
                }
                WorkletEvent::ProcessorError { node_id, message } => {
                    let fields = events::HostEventFields {
                        message: Some(message),
                        ..events::HostEventFields::default()
                    };
                    self.fire(
                        events::ListenerTarget::Object(node_id),
                        "processorerror",
                        fields,
                    )?;
                }
            }
        }
        let finished: Vec<Decoded> = self
            .audio
            .finished
            .as_ref()
            .map(|(_, receiver)| receiver.try_iter().collect())
            .unwrap_or_default();
        for (key, channels) in finished {
            let Some(index) = self.audio.decodes.iter().position(|each| each.key == key) else {
                continue;
            };
            let decoding = self.audio.decodes.remove(index);
            processed += 1;
            let (callback, outcome) = match channels {
                Some(channels) => {
                    let state =
                        AudioObject::Buffer(BufferState::new(decoding.rate as f32, channels));
                    let buffer = Value::Object(self.new_audio_object(AudioClass::Buffer, state));
                    (decoding.success, PromiseOutcome::Fulfilled(buffer))
                }
                None => {
                    let error = dom_exception("EncodingError", "Unable to decode audio data");
                    (decoding.failure, PromiseOutcome::Rejected(error))
                }
            };
            if is_callable(&callback) {
                let value = match &outcome {
                    PromiseOutcome::Fulfilled(value) | PromiseOutcome::Rejected(value) => {
                        value.clone()
                    }
                    PromiseOutcome::Pending => Value::Undefined,
                };
                self.schedule_callback(callback, vec![value]);
            }
            self.settle_promise(&decoding.promise, outcome);
        }
        let ended: Vec<u32> = self
            .audio
            .objects
            .values()
            .filter_map(|object| match object {
                AudioObject::Context(context) => Some(context.render.take_ended()),
                _ => None,
            })
            .flatten()
            .collect();
        for id in ended {
            processed += 1;
            let Some(AudioObject::Node(NodeState {
                context,
                kind: NodeKind::Source(source),
                ..
            })) = self.audio.objects.get_mut(&id)
            else {
                continue;
            };
            source.playing = false;
            let context = *context;
            if let Some(AudioObject::Context(context)) = self.audio.objects.get_mut(&context) {
                context.playing.retain(|playing| *playing != id);
            }
            let event = self.new_event("Event", "ended".to_string(), false, false, false, true);
            self.dispatch(&event, events::ListenerTarget::Object(id))?;
            self.held_targets.remove(&id);
        }
        // a channel's view goes once script lets go of it, so samples are not held twice
        for object in self.audio.objects.values_mut() {
            let AudioObject::Buffer(buffer) = object else {
                continue;
            };
            for channel in 0..buffer.views.len() {
                let unused = buffer.views[channel].as_ref().is_some_and(|view| {
                    Rc::strong_count(view) == 1 && Rc::strong_count(&view.borrow().buffer) == 1
                });
                if unused {
                    buffer.sync(channel);
                    buffer.views[channel] = None;
                }
            }
        }
        Ok(processed)
    }

    fn decode_audio(&mut self, id: u32, arguments: &[Value]) -> Value {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let Value::Bytes(bytes) = argument(0) else {
            let error = self.make_error(
                "TypeError",
                "Failed to execute 'decodeAudioData' on 'BaseAudioContext': parameter 1 is not of type 'ArrayBuffer'.",
            );
            return Value::Promise(self.rejected_promise_value(error));
        };
        if self.is_shared_buffer(&bytes) {
            let error = self.make_error("TypeError", "decodeAudioData requires an ArrayBuffer");
            return Value::Promise(self.rejected_promise_value(error));
        }
        if bytes.borrow().detached || self.is_immutable_buffer(&bytes) {
            let error = dom_exception("DataCloneError", "Cannot detach the audio buffer");
            let failure = argument(2);
            if is_callable(&failure) {
                self.schedule_callback(failure, vec![error.clone()]);
            }
            return Value::Promise(self.rejected_promise_value(error));
        }
        let bytes = {
            let mut buffer = bytes.borrow_mut();
            buffer.detached = true;
            std::mem::take(&mut buffer.bytes)
        };
        let decoder = self.media.decoder.clone();
        let rate = self.audio.context(id).rate;
        self.audio.next_decode += 1;
        let key = self.audio.next_decode;
        let sender = self.audio.finished.get_or_insert_with(channel).0.clone();
        let waker = self.audio.waker.clone();
        let promise = Self::pending_promise();
        let spawned = std::thread::Builder::new()
            .name("ceri-audio-decode".to_string())
            .spawn(move || {
                let _ = sender.send((key, decode(bytes, rate, decoder.as_deref())));
                if let Some(waker) = waker {
                    waker();
                }
            });
        if spawned.is_err() {
            let error = dom_exception("EncodingError", "Unable to decode audio data");
            self.settle_promise(&promise, PromiseOutcome::Rejected(error));
        } else {
            self.audio.decodes.push(Decoding {
                key,
                promise: promise.clone(),
                success: argument(1),
                failure: argument(2),
                rate,
            });
        }
        Value::Promise(promise)
    }

    fn connect_audio(&mut self, id: u32, arguments: &[Value]) -> Result<Value, ScriptError> {
        let target = arguments.first().cloned().unwrap_or(Value::Undefined);
        let target_id = audio_id(&target).filter(|target| {
            matches!(
                self.audio.get(*target),
                Some(AudioObject::Node(_) | AudioObject::Param(_))
            )
        });
        let Some(target_id) = target_id else {
            return Err(self.type_error(
                "Failed to execute 'connect' on 'AudioNode': parameter 1 is not of type 'AudioNode'.",
            ));
        };
        let Some(AudioObject::Node(target_node)) = self.audio.get(target_id) else {
            return Err(self.audio_error(
                "NotSupportedError",
                "Connecting a node to an AudioParam is not supported.",
            ));
        };
        let target_context = target_node.context;
        let inputs = if matches!(target_node.kind, NodeKind::Source(_)) {
            0
        } else {
            1
        };
        let context = self.audio.node(id).context;
        let outputs = self.node_outputs(id);
        let index = |runtime: &mut Self, at: usize| match arguments.get(at) {
            None | Some(Value::Undefined) => Ok(0),
            Some(value) => Ok(to_u32(runtime.coerce_number(value.clone())?)),
        };
        let output = index(self, 1)?;
        if output >= outputs {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!("output index ({output}) exceeds number of outputs ({outputs})."),
            ));
        }
        let input = index(self, 2)?;
        if input >= inputs {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!("input index ({input}) exceeds number of inputs ({inputs})."),
            ));
        }
        if target_context != context {
            return Err(self.audio_error(
                "InvalidAccessError",
                "cannot connect to an AudioNode belonging to a different audio context.",
            ));
        }
        let Value::Object(handle) = &target else {
            unreachable!("audio ids come from objects")
        };
        let node = self.audio.node(id);
        if !node.outputs.iter().any(|(output, _)| *output == target_id) {
            node.outputs.push((target_id, handle.clone()));
        }
        self.refresh_voices(context);
        Ok(target)
    }

    fn node_outputs(&mut self, id: u32) -> u32 {
        match self.audio.node(id).kind {
            NodeKind::Destination | NodeKind::MediaStreamDestination(_) => 0,
            _ => 1,
        }
    }

    fn disconnect_audio(&mut self, id: u32, arguments: &[Value]) -> Result<(), ScriptError> {
        let argument = arguments.first().cloned().unwrap_or(Value::Undefined);
        let context = self.audio.node(id).context;
        let target = audio_id(&argument).filter(|target| {
            matches!(
                self.audio.get(*target),
                Some(AudioObject::Node(_) | AudioObject::Param(_))
            )
        });
        match (target, argument) {
            (Some(target), _) => {
                let outputs = &mut self.audio.node(id).outputs;
                let before = outputs.len();
                outputs.retain(|(output, _)| *output != target);
                if outputs.len() == before {
                    return Err(self.audio_error(
                        "InvalidAccessError",
                        "the given destination is not connected.",
                    ));
                }
            }
            (None, Value::Undefined) => self.audio.node(id).outputs.clear(),
            (None, value) => {
                let output = to_u32(self.coerce_number(value)?);
                let outputs = self.node_outputs(id);
                if output >= outputs {
                    return Err(self.audio_error(
                        "IndexSizeError",
                        &format!("output index ({output}) exceeds number of outputs ({outputs})."),
                    ));
                }
                self.audio.node(id).outputs.clear();
            }
        }
        self.refresh_voices(context);
        Ok(())
    }

    fn float32_argument(
        &mut self,
        value: Value,
        method: &str,
    ) -> Result<TypedArrayHandle, ScriptError> {
        match value {
            Value::TypedArray(array) if array.borrow().kind == ElementKind::Float32 => Ok(array),
            _ => Err(self.type_error(format!(
                "Failed to execute '{method}' on 'AudioBuffer': parameter 1 is not of type 'Float32Array'."
            ))),
        }
    }

    fn channel_index(&mut self, id: u32, value: Value) -> Result<usize, ScriptError> {
        let channel = to_u32(self.coerce_number(value)?);
        let channels = self.audio.buffer(id).channels.len();
        if channel as usize >= channels {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!(
                    "The channel index provided ({channel}) is outside the range [0, {channels})."
                ),
            ));
        }
        Ok(channel as usize)
    }

    fn start_index(&mut self, id: u32, value: Value) -> Result<usize, ScriptError> {
        let start = match value {
            Value::Undefined => 0,
            value => to_u32(self.coerce_number(value)?),
        };
        let length = self.audio.buffer(id).length;
        if start as usize > length {
            return Err(self.audio_error(
                "IndexSizeError",
                &format!("The bufferOffset provided ({start}) is greater than the buffer length ({length})."),
            ));
        }
        Ok(start as usize)
    }

    fn new_media_element_source(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
        element: Value,
    ) -> Result<Value, ScriptError> {
        let element = match element {
            Value::Element(element) if self.is_media_element(element.id) => element,
            _ => {
                return Err(self.type_error(
                    "Failed to create a 'MediaElementAudioSourceNode': the element is not of type 'HTMLMediaElement'.",
                ));
            }
        };
        let node = element.id;
        if self.is_captured(node) {
            return Err(self.audio_error(
                "InvalidStateError",
                "The media element is already connected to a different MediaElementAudioSourceNode.",
            ));
        }
        let state = self.audio.context(context);
        let (render, rate) = (state.render.clone(), state.rate);
        let object = self.new_audio_object_with(
            prototype,
            AudioObject::Node(NodeState {
                context,
                kind: NodeKind::MediaElement(element),
                outputs: Vec::new(),
            }),
        );
        let id = object_id(&object).expect("audio nodes are event targets");
        self.capture_media(node, Capture::new(id, object.clone(), render, rate));
        Ok(Value::Object(object))
    }

    fn new_media_stream_destination_node(
        &mut self,
        context: u32,
        prototype: ObjectHandle,
    ) -> ObjectHandle {
        let (render, rate) = {
            let ctx = self.audio.context(context);
            (ctx.render.clone(), ctx.rate)
        };
        let stream = self.new_audio_media_stream(context, render, rate);
        self.new_audio_object_with(
            prototype,
            AudioObject::Node(NodeState {
                context,
                kind: NodeKind::MediaStreamDestination(stream),
                outputs: Vec::new(),
            }),
        )
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_convolver_shaper(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::ConvolverBuffer => {
                let NodeKind::Convolver(c) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(c.buffer.clone().map_or(Value::Null, Value::Object))
            }
            AudioMember::SetConvolverBuffer => {
                let value = argument(0);
                let context = self.audio.node(id).context;
                let ctx_rate = self.audio.context(context).rate;
                if matches!(value, Value::Null) {
                    let NodeKind::Convolver(c) = &mut self.audio.node(id).kind else {
                        unreachable!("checked against interface");
                    };
                    c.buffer = None;
                    c.ir_channels = None;
                    c.dirty = true;
                    self.refresh_voices(context);
                    return Ok(Value::Undefined);
                }
                let buf_id = audio_id(&value)
                    .filter(|bid| matches!(self.audio.get(*bid), Some(AudioObject::Buffer(_))));
                let (Some(buf_id), Value::Object(buf_handle)) = (buf_id, value) else {
                    return Err(self.type_error(
                        "Failed to set the 'buffer' property on 'ConvolverNode': value is not of type 'AudioBuffer'.",
                    ));
                };
                let (channels, buf_rate) = {
                    let state = self.audio.buffer(buf_id);
                    for ch in 0..state.channels.len() {
                        state.sync(ch);
                    }
                    let chs: Vec<Vec<f32>> = state.channels.iter().map(|c| c.to_vec()).collect();
                    (chs, state.rate.round() as u32)
                };
                if !matches!(channels.len(), 1 | 2 | 4) {
                    return Err(self.audio_error(
                        "NotSupportedError",
                        &format!(
                            "The number of channels of the impulse response ({}) is not supported (expected 1, 2, or 4).",
                            channels.len()
                        ),
                    ));
                }
                if buf_rate != ctx_rate {
                    return Err(self.audio_error(
                        "NotSupportedError",
                        &format!(
                            "The buffer sample rate of {buf_rate} does not match the context rate of {ctx_rate}."
                        ),
                    ));
                }
                if channels[0].is_empty() {
                    return Err(self.audio_error(
                        "NotSupportedError",
                        "ConvolverNode impulse response buffer must be non-empty.",
                    ));
                }
                {
                    let NodeKind::Convolver(c) = &mut self.audio.node(id).kind else {
                        unreachable!("checked against interface");
                    };
                    c.buffer = Some(buf_handle);
                    c.ir_channels = Some(channels);
                    c.ir_sample_rate = buf_rate;
                    c.dirty = true;
                }
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::ConvolverNormalize => {
                let NodeKind::Convolver(c) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Bool(c.normalize))
            }
            AudioMember::SetConvolverNormalize => {
                let norm = argument(0).truthy();
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::Convolver(c) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    c.normalize = norm;
                    c.dirty = true;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::WaveShaperCurve => {
                let NodeKind::WaveShaper(ws) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(ws.curve_view.clone().map_or(Value::Null, Value::TypedArray))
            }
            AudioMember::SetWaveShaperCurve => {
                let value = argument(0);
                let context = self.audio.node(id).context;
                if matches!(value, Value::Null) {
                    let NodeKind::WaveShaper(ws) = &mut self.audio.node(id).kind else {
                        unreachable!("checked against interface");
                    };
                    ws.curve_view = None;
                    ws.curve = None;
                    ws.dirty = true;
                    self.refresh_voices(context);
                    return Ok(Value::Undefined);
                }
                let (view_handle, samples) = match value {
                    Value::TypedArray(array) if array.borrow().kind == ElementKind::Float32 => {
                        let samples = {
                            let view = array.borrow();
                            let bytes = view.buffer.borrow();
                            read_floats(
                                &bytes
                                    .slice(super::typed::byte_range(&view))
                                    .unwrap_or_default(),
                            )
                        };
                        (array, samples)
                    }
                    other if !is_primitive(&other) => {
                        let items = self.iterate_to_vec(other)?;
                        let mut samples = Vec::with_capacity(items.len());
                        for item in items {
                            samples.push(self.coerce_number(item)? as f32);
                        }
                        let mut raw = Vec::with_capacity(samples.len() * 4);
                        for &s in &samples {
                            raw.extend_from_slice(&s.to_le_bytes());
                        }
                        let end = raw.len();
                        let Value::TypedArray(array) = typed::new_typed(
                            ElementKind::Float32,
                            Rc::new(RefCell::new(raw.into())),
                            0,
                            end,
                        ) else {
                            unreachable!("new_typed creates typed arrays");
                        };
                        (array, samples)
                    }
                    _ => {
                        return Err(self.type_error(
                            "Failed to set the 'curve' property on 'WaveShaperNode': value is not of type 'Float32Array'.",
                        ));
                    }
                };
                if samples.len() < 2 {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        "Failed to set the 'curve' property on 'WaveShaperNode': The curve length provided is less than 2.",
                    ));
                }
                {
                    let NodeKind::WaveShaper(ws) = &mut self.audio.node(id).kind else {
                        unreachable!("checked against interface");
                    };
                    ws.curve_view = Some(view_handle);
                    ws.curve = Some(samples);
                    ws.dirty = true;
                }
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::WaveShaperOversample => {
                let NodeKind::WaveShaper(ws) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::String(
                    waveshaper_oversample_name(ws.oversample).into(),
                ))
            }
            AudioMember::SetWaveShaperOversample => {
                let name = self.coerce_string(argument(0))?;
                let Some(kind) = parse_waveshaper_oversample(&name) else {
                    return Err(self.type_error(format!(
                        "The provided value '{name}' is not a valid enum value of type OverSampleType."
                    )));
                };
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::WaveShaper(ws) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    ws.oversample = kind;
                    ws.dirty = true;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::MediaStreamDestStream => {
                let NodeKind::MediaStreamDestination(stream) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Object(stream.clone()))
            }
            AudioMember::MediaElement => {
                let NodeKind::MediaElement(element) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Element(element.clone()))
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_dsp(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::BiquadType => {
                let NodeKind::Biquad(bq) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::String(biquad_type_name(bq.filter_type).into()))
            }
            AudioMember::SetBiquadType => {
                let name = self.coerce_string(argument(0))?;
                let Some(kind) = parse_biquad_type(&name) else {
                    return Err(self.type_error(format!(
                        "The provided value '{name}' is not a valid enum value of type BiquadFilterType."
                    )));
                };
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::Biquad(bq) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    bq.filter_type = kind;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::BiquadFrequency
            | AudioMember::BiquadDetune
            | AudioMember::BiquadQ
            | AudioMember::BiquadGain => {
                let NodeKind::Biquad(bq) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                let param = match member {
                    AudioMember::BiquadFrequency => bq.frequency.clone(),
                    AudioMember::BiquadDetune => bq.detune.clone(),
                    AudioMember::BiquadQ => bq.q.clone(),
                    _ => bq.gain.clone(),
                };
                Ok(Value::Object(param))
            }
            AudioMember::BiquadGetFrequencyResponse => {
                let freq_arr = self.float32_argument(argument(0), "getFrequencyResponse")?;
                let mag_arr = self.float32_argument(argument(1), "getFrequencyResponse")?;
                let phase_arr = self.float32_argument(argument(2), "getFrequencyResponse")?;
                let freqs = {
                    let view = freq_arr.borrow();
                    let bytes = view.buffer.borrow();
                    read_floats(
                        &bytes
                            .slice(super::typed::byte_range(&view))
                            .unwrap_or_default(),
                    )
                };
                let mag_len = super::typed::element_count(&mag_arr.borrow());
                let phase_len = super::typed::element_count(&phase_arr.borrow());
                if freqs.len() != mag_len || freqs.len() != phase_len {
                    return Err(self.audio_error(
                        "InvalidAccessError",
                        "Float32Array arguments to getFrequencyResponse must have matching lengths.",
                    ));
                }
                let context = self.audio.node(id).context;
                let rate = self.audio.context(context).rate;
                let params = self.audio.biquad_params(id).unwrap_or_default();
                let filter = BiquadFilter::new(params, rate);
                let resp = filter.frequency_response(&freqs, rate);
                let nyquist = rate as f32 * 0.5;
                let mut mags = Vec::with_capacity(freqs.len());
                let mut phases = Vec::with_capacity(freqs.len());
                for (i, &freq) in freqs.iter().enumerate() {
                    if !freq.is_finite() || freq < 0.0 || freq > nyquist {
                        mags.push(f32::NAN);
                        phases.push(f32::NAN);
                    } else {
                        mags.push(resp[i].0);
                        phases.push(resp[i].1);
                    }
                }
                {
                    let view = mag_arr.borrow();
                    let range = super::typed::byte_range(&view);
                    let mut bytes = view.buffer.borrow_mut();
                    if let Some(window) = bytes.bytes.get_mut(range) {
                        write_floats(window, &mags);
                    }
                }
                {
                    let view = phase_arr.borrow();
                    let range = super::typed::byte_range(&view);
                    let mut bytes = view.buffer.borrow_mut();
                    if let Some(window) = bytes.bytes.get_mut(range) {
                        write_floats(window, &phases);
                    }
                }
                Ok(Value::Undefined)
            }
            AudioMember::CompressorThreshold
            | AudioMember::CompressorKnee
            | AudioMember::CompressorRatio
            | AudioMember::CompressorAttack
            | AudioMember::CompressorRelease => {
                let NodeKind::Compressor(c) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                let param = match member {
                    AudioMember::CompressorThreshold => c.threshold.clone(),
                    AudioMember::CompressorKnee => c.knee.clone(),
                    AudioMember::CompressorRatio => c.ratio.clone(),
                    AudioMember::CompressorAttack => c.attack.clone(),
                    _ => c.release.clone(),
                };
                Ok(Value::Object(param))
            }
            AudioMember::CompressorReduction => {
                let context = self.audio.node(id).context;
                let reduction = match self.audio.get(context) {
                    Some(AudioObject::Context(ctx)) => {
                        if let Some(slot) = ctx.graph_slots.iter().position(|&nid| nid == id) {
                            let graph = ctx.graph.lock().unwrap_or_else(PoisonError::into_inner);
                            match graph.nodes().get(slot) {
                                Some(AudioGraphNode::DynamicsCompressor(comp)) => {
                                    comp.reduction_db()
                                }
                                _ => 0.0,
                            }
                        } else {
                            0.0
                        }
                    }
                    _ => 0.0,
                };
                Ok(Value::Number(f64::from(reduction)))
            }
            AudioMember::DelayTime => {
                let NodeKind::Delay(d) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Object(d.delay_time.clone()))
            }
            AudioMember::PannerPan => {
                let NodeKind::Panner(p) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Object(p.pan.clone()))
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_analyser(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let tap = match &self.audio.node(id).kind {
            NodeKind::Analyser(a) => a.tap.clone(),
            _ => unreachable!("checked against interface"),
        };
        match member {
            AudioMember::AnalyserFftSize => {
                let sz = tap
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .fft_size();
                Ok(Value::Number(sz as f64))
            }
            AudioMember::SetAnalyserFftSize => {
                let val = to_u32(self.coerce_number(argument(0))?) as usize;
                if !(32..=32_768).contains(&val) || !val.is_power_of_two() {
                    return Err(self.audio_error(
                        "IndexSizeError",
                        &format!(
                            "The value provided ({val}) is not a power of two in [32, 32768]."
                        ),
                    ));
                }
                tap.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .set_fft_size(val);
                Ok(Value::Undefined)
            }
            AudioMember::AnalyserFrequencyBinCount => {
                let bins = tap
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .frequency_bin_count();
                Ok(Value::Number(bins as f64))
            }
            AudioMember::AnalyserMinDecibels => {
                let NodeKind::Analyser(a) = &self.audio.node(id).kind else {
                    unreachable!();
                };
                Ok(Value::Number(f64::from(a.min_db)))
            }
            AudioMember::SetAnalyserMinDecibels => {
                let val = self.finite(argument(0), "double")? as f32;
                let NodeKind::Analyser(a) = &mut self.audio.node(id).kind else {
                    unreachable!();
                };
                if val >= a.max_db {
                    return Err(self.audio_error(
                        "IndexSizeError",
                        "minDecibels must be strictly less than maxDecibels.",
                    ));
                }
                a.min_db = val;
                let max_db = a.max_db;
                tap.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .set_decibel_range(val, max_db);
                Ok(Value::Undefined)
            }
            AudioMember::AnalyserMaxDecibels => {
                let NodeKind::Analyser(a) = &self.audio.node(id).kind else {
                    unreachable!();
                };
                Ok(Value::Number(f64::from(a.max_db)))
            }
            AudioMember::SetAnalyserMaxDecibels => {
                let val = self.finite(argument(0), "double")? as f32;
                let NodeKind::Analyser(a) = &mut self.audio.node(id).kind else {
                    unreachable!();
                };
                if val <= a.min_db {
                    return Err(self.audio_error(
                        "IndexSizeError",
                        "maxDecibels must be strictly greater than minDecibels.",
                    ));
                }
                a.max_db = val;
                let min_db = a.min_db;
                tap.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .set_decibel_range(min_db, val);
                Ok(Value::Undefined)
            }
            AudioMember::AnalyserSmoothing => {
                let NodeKind::Analyser(a) = &self.audio.node(id).kind else {
                    unreachable!();
                };
                Ok(Value::Number(f64::from(a.smoothing)))
            }
            AudioMember::SetAnalyserSmoothing => {
                let val = self.finite(argument(0), "double")? as f32;
                if !(0.0..=1.0).contains(&val) {
                    return Err(self.audio_error(
                        "IndexSizeError",
                        "smoothingTimeConstant must be within [0, 1].",
                    ));
                }
                let NodeKind::Analyser(a) = &mut self.audio.node(id).kind else {
                    unreachable!();
                };
                a.smoothing = val;
                tap.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .set_smoothing_time_constant(val);
                Ok(Value::Undefined)
            }
            AudioMember::AnalyserGetFloatFrequencyData
            | AudioMember::AnalyserGetFloatTimeDomainData => {
                let arr = self.float32_argument(argument(0), "AnalyserNode")?;
                let len = super::typed::element_count(&arr.borrow());
                let mut out = vec![0.0f32; len];
                let mut guard = tap.lock().unwrap_or_else(PoisonError::into_inner);
                if member == AudioMember::AnalyserGetFloatFrequencyData {
                    guard.get_float_frequency_data(&mut out);
                } else {
                    guard.get_float_time_domain_data(&mut out);
                }
                drop(guard);
                let view = arr.borrow();
                let range = super::typed::byte_range(&view);
                let mut bytes = view.buffer.borrow_mut();
                if let Some(window) = bytes.bytes.get_mut(range) {
                    write_floats(window, &out);
                }
                Ok(Value::Undefined)
            }
            AudioMember::AnalyserGetByteFrequencyData
            | AudioMember::AnalyserGetByteTimeDomainData => {
                let Value::TypedArray(arr) = argument(0) else {
                    return Err(self.type_error(
                        "Failed to execute method on 'AnalyserNode': parameter 1 is not of type 'Uint8Array'.",
                    ));
                };
                if arr.borrow().kind != ElementKind::Uint8 {
                    return Err(self.type_error(
                        "Failed to execute method on 'AnalyserNode': parameter 1 is not of type 'Uint8Array'.",
                    ));
                }
                let view = arr.borrow();
                let range = super::typed::byte_range(&view);
                let mut bytes = view.buffer.borrow_mut();
                if let Some(window) = bytes.bytes.get_mut(range) {
                    let mut guard = tap.lock().unwrap_or_else(PoisonError::into_inner);
                    if member == AudioMember::AnalyserGetByteFrequencyData {
                        guard.get_byte_frequency_data(window);
                    } else {
                        guard.get_byte_time_domain_data(window);
                    }
                }
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn resolve_worklet_module_source(&mut self, reference: &str) -> Result<String, String> {
        let trimmed = reference.trim();
        if let Some((_, bytes)) = crate::image::decode_data_url(trimmed) {
            return String::from_utf8(bytes).map_err(|_| "worklet module is not UTF-8".to_string());
        }
        if let Some((_, bytes)) = self.object_url(trimmed) {
            return String::from_utf8(bytes).map_err(|_| "worklet module is not UTF-8".to_string());
        }
        let base_url = self
            .base_url
            .clone()
            .unwrap_or_else(|| self.location.borrow().clone());
        let url = base_url.resolve(trimmed).map_err(|e| e.to_string())?;
        let resources = self.resources.clone().unwrap_or_default();
        let provider = self.resource_provider.clone();
        let resource = resolve_runtime_resource(&resources, provider.as_deref(), &url)
            .map_err(|e| e.message)?
            .ok_or_else(|| format!("worklet module {} was not found", url.path()))?;
        if resource.body().len() > MAX_WORKER_SOURCE_BYTES {
            return Err(format!("worklet module exceeds {WORKER_SOURCE_LIMIT}"));
        }
        String::from_utf8(resource.body().to_vec())
            .map_err(|_| "worklet module is not UTF-8".to_string())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_worklet(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::WorkletAddModule => {
                let url_val = argument(0);
                if matches!(url_val, Value::Undefined) {
                    return Ok(Value::Promise(self.rejected_promise_value(self.make_error(
                        "TypeError",
                        "Failed to execute 'addModule' on 'Worklet': 1 argument required, but only 0 present.",
                    ))));
                }
                let reference = self.coerce_string(url_val)?;
                let context_id = match self.audio.get(id) {
                    Some(AudioObject::Worklet(ctx_id)) => *ctx_id,
                    _ => unreachable!("checked against interface"),
                };
                if self.audio.context(context_id).state == "closed" {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "InvalidStateError",
                        "Cannot call addModule on a closed AudioContext.",
                    ))));
                }
                let source = match self.resolve_worklet_module_source(&reference) {
                    Ok(src) => src,
                    Err(msg) => {
                        return Ok(Value::Promise(
                            self.rejected_promise_value(dom_exception("AbortError", &msg)),
                        ));
                    }
                };
                let rate = self.audio.context(context_id).rate;
                let tx = {
                    let ctx = self.audio.context(context_id);
                    if ctx.worklet_host.is_none() {
                        match WorkletHost::spawn(rate) {
                            Ok(host) => ctx.worklet_host = Some(host),
                            Err(msg) => {
                                return Ok(Value::Promise(
                                    self.rejected_promise_value(dom_exception("AbortError", &msg)),
                                ));
                            }
                        }
                    }
                    ctx.worklet_host.as_ref().unwrap().tx.clone()
                };
                let (reply_tx, reply_rx) = channel();
                if tx
                    .send(WorkletCommand::AddModule {
                        source,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "AbortError",
                        "AudioWorklet thread stopped",
                    ))));
                }
                match reply_rx.recv() {
                    Ok(Ok(registered)) => {
                        if let Some(host) = self.audio.context(context_id).worklet_host.as_mut() {
                            for (name, descs) in registered {
                                host.registered.insert(name, descs);
                            }
                        }
                        Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)))
                    }
                    Ok(Err(msg)) => Ok(Value::Promise(
                        self.rejected_promise_value(dom_exception("AbortError", &msg)),
                    )),
                    Err(_) => Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "AbortError",
                        "AudioWorklet module failed",
                    )))),
                }
            }
            AudioMember::WorkletParameters => {
                let NodeKind::Worklet(w) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Object(w.params_map.clone()))
            }
            AudioMember::WorkletPort => {
                let NodeKind::Worklet(w) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Object(w.port.clone()))
            }
            AudioMember::WorkletPortPostMessage => {
                let (context_id, processor_id, closed) = match self.audio.get(id) {
                    Some(AudioObject::WorkletPort(p)) => (p.context, p.processor_id, p.closed),
                    _ => unreachable!("checked against interface"),
                };
                if closed {
                    return Ok(Value::Undefined);
                }
                let payload = argument(0);
                let cloned = clone_payload(&payload, MAX_CLONE_BYTES)?;
                if let Some(AudioObject::Context(ctx)) = self.audio.get(context_id)
                    && let Some(host) = &ctx.worklet_host
                {
                    let _ = host.tx.send(WorkletCommand::PostToProcessor {
                        id: processor_id,
                        message: cloned,
                    });
                }
                Ok(Value::Undefined)
            }
            AudioMember::WorkletPortStart => Ok(Value::Undefined),
            AudioMember::WorkletPortClose => {
                if let Some(AudioObject::WorkletPort(p)) = self.audio.objects.get_mut(&id) {
                    p.closed = true;
                }
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_param(
        &mut self,
        id: u32,
        member: AudioMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::ParamValue => Ok(Value::Number(f64::from(self.audio.param(id).value))),
            AudioMember::SetParamValue => {
                let value = self.finite(argument(0), "float")? as f32;
                let context = {
                    let param = self.audio.param(id);
                    param.value = value.clamp(param.min, param.max);
                    param.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::DefaultValue => Ok(Value::Number(f64::from(self.audio.param(id).default))),
            AudioMember::MinValue => Ok(Value::Number(f64::from(self.audio.param(id).min))),
            AudioMember::MaxValue => Ok(Value::Number(f64::from(self.audio.param(id).max))),
            AudioMember::ParamSetValueAtTime
            | AudioMember::ParamLinearRampToValueAtTime
            | AudioMember::ParamExponentialRampToValueAtTime => {
                let value = self.finite(argument(0), "float")? as f32;
                let time = self.finite(argument(1), "double")?;
                if time < 0.0 {
                    return Err(self.range_error("AudioParam event time must be non-negative."));
                }
                if member == AudioMember::ParamExponentialRampToValueAtTime && value == 0.0 {
                    return Err(self.range_error(
                        "The float target value provided (0) should not be in the range (-0, 0].",
                    ));
                }
                let context = {
                    let param = self.audio.param(id);
                    param.value = value.clamp(param.min, param.max);
                    param.context
                };
                self.refresh_voices(context);
                Ok(this)
            }
            AudioMember::ParamSetTargetAtTime => {
                let target = self.finite(argument(0), "float")? as f32;
                let start = self.finite(argument(1), "double")?;
                let constant = self.finite(argument(2), "float")?;
                if start < 0.0 || constant < 0.0 {
                    return Err(
                        self.range_error("AudioParam setTargetAtTime times must be non-negative.")
                    );
                }
                let context = {
                    let param = self.audio.param(id);
                    param.value = target.clamp(param.min, param.max);
                    param.context
                };
                self.refresh_voices(context);
                Ok(this)
            }
            AudioMember::ParamCancelScheduledValues => {
                let time = self.finite(argument(0), "double")?;
                if time < 0.0 {
                    return Err(
                        self.range_error("cancelScheduledValues time must be non-negative.")
                    );
                }
                Ok(this)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_param_map(
        &mut self,
        id: u32,
        member: AudioMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let entries = match self.audio.get(id) {
            Some(AudioObject::ParamMap(map)) => map.entries.clone(),
            _ => unreachable!("checked against interface"),
        };
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::ParamMapSize => Ok(Value::Number(entries.len() as f64)),
            AudioMember::ParamMapGet => {
                let key = self.coerce_string(argument(0))?;
                Ok(entries
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map_or(Value::Undefined, |(_, p)| Value::Object(p.clone())))
            }
            AudioMember::ParamMapHas => {
                let key = self.coerce_string(argument(0))?;
                Ok(Value::Bool(entries.iter().any(|(k, _)| *k == key)))
            }
            AudioMember::ParamMapKeys => Ok(Self::new_array(
                entries
                    .into_iter()
                    .map(|(k, _)| Value::String(k.into()))
                    .collect(),
            )),
            AudioMember::ParamMapValues => Ok(Self::new_array(
                entries.into_iter().map(|(_, p)| Value::Object(p)).collect(),
            )),
            AudioMember::ParamMapEntries => Ok(Self::new_array(
                entries
                    .into_iter()
                    .map(|(k, p)| Self::new_array(vec![Value::String(k.into()), Value::Object(p)]))
                    .collect(),
            )),
            AudioMember::ParamMapForEach => {
                let callback = argument(0);
                let this_arg = argument(1);
                if !is_callable(&callback) {
                    return Err(
                        self.type_error("AudioParamMap.forEach requires a callback function")
                    );
                }
                for (k, p) in entries {
                    self.call_function(
                        callback.clone(),
                        this_arg.clone(),
                        vec![Value::Object(p), Value::String(k.into()), this.clone()],
                    )?;
                }
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_spatial_panner(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::SpatialPanningModel => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::String(sp.panning_model.into()))
            }
            AudioMember::SetSpatialPanningModel => {
                let s = self.coerce_string(argument(0))?;
                let model = match s.as_str() {
                    "equalpower" => "equalpower",
                    "HRTF" => "HRTF",
                    _ => {
                        return Err(self.type_error(format!(
                            "The provided value '{s}' is not a valid enum value of type PanningModelType."
                        )));
                    }
                };
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    sp.panning_model = model;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::SpatialDistanceModel => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::String(sp.distance_model.into()))
            }
            AudioMember::SetSpatialDistanceModel => {
                let s = self.coerce_string(argument(0))?;
                let model = match s.as_str() {
                    "linear" => "linear",
                    "inverse" => "inverse",
                    "exponential" => "exponential",
                    _ => {
                        return Err(self.type_error(format!(
                            "The provided value '{s}' is not a valid enum value of type DistanceModelType."
                        )));
                    }
                };
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    sp.distance_model = model;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::SpatialRefDistance => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Number(sp.ref_distance))
            }
            AudioMember::SetSpatialRefDistance => {
                let val = self.finite(argument(0), "double")?;
                if val < 0.0 {
                    return Err(self.range_error("refDistance must be non-negative."));
                }
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    sp.ref_distance = val;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::SpatialMaxDistance => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Number(sp.max_distance))
            }
            AudioMember::SetSpatialMaxDistance => {
                let val = self.finite(argument(0), "double")?;
                if val <= 0.0 {
                    return Err(self.range_error("maxDistance must be positive."));
                }
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    sp.max_distance = val;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::SpatialRolloffFactor => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Number(sp.rolloff_factor))
            }
            AudioMember::SetSpatialRolloffFactor => {
                let val = self.finite(argument(0), "double")?;
                if val < 0.0 {
                    return Err(self.range_error("rolloffFactor must be non-negative."));
                }
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    sp.rolloff_factor = val;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::SpatialConeInnerAngle => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Number(sp.cone_inner_angle))
            }
            AudioMember::SetSpatialConeInnerAngle => {
                let val = self.finite(argument(0), "double")?;
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    sp.cone_inner_angle = val;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::SpatialConeOuterAngle => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Number(sp.cone_outer_angle))
            }
            AudioMember::SetSpatialConeOuterAngle => {
                let val = self.finite(argument(0), "double")?;
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    sp.cone_outer_angle = val;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::SpatialConeOuterGain => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                Ok(Value::Number(sp.cone_outer_gain))
            }
            AudioMember::SetSpatialConeOuterGain => {
                let val = self.finite(argument(0), "double")?;
                if !(0.0..=1.0).contains(&val) {
                    return Err(
                        self.audio_error("InvalidStateError", "coneOuterGain must be in [0, 1].")
                    );
                }
                let context = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &mut node.kind else {
                        unreachable!("checked against interface");
                    };
                    sp.cone_outer_gain = val;
                    node.context
                };
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::SpatialPosX
            | AudioMember::SpatialPosY
            | AudioMember::SpatialPosZ
            | AudioMember::SpatialOrientX
            | AudioMember::SpatialOrientY
            | AudioMember::SpatialOrientZ => {
                let NodeKind::SpatialPanner(sp) = &self.audio.node(id).kind else {
                    unreachable!("checked against interface");
                };
                let handle = match member {
                    AudioMember::SpatialPosX => sp.position_x.clone(),
                    AudioMember::SpatialPosY => sp.position_y.clone(),
                    AudioMember::SpatialPosZ => sp.position_z.clone(),
                    AudioMember::SpatialOrientX => sp.orientation_x.clone(),
                    AudioMember::SpatialOrientY => sp.orientation_y.clone(),
                    _ => sp.orientation_z.clone(),
                };
                Ok(Value::Object(handle))
            }
            AudioMember::SpatialSetPosition | AudioMember::SpatialSetOrientation => {
                let x = self.finite(argument(0), "float")? as f32;
                let y = self.finite(argument(1), "float")? as f32;
                let z = self.finite(argument(2), "float")? as f32;
                let (context, px, py, pz) = {
                    let node = self.audio.node(id);
                    let NodeKind::SpatialPanner(sp) = &node.kind else {
                        unreachable!("checked against interface");
                    };
                    if member == AudioMember::SpatialSetPosition {
                        (
                            node.context,
                            sp.position_x.clone(),
                            sp.position_y.clone(),
                            sp.position_z.clone(),
                        )
                    } else {
                        (
                            node.context,
                            sp.orientation_x.clone(),
                            sp.orientation_y.clone(),
                            sp.orientation_z.clone(),
                        )
                    }
                };
                self.audio.set_param_raw(&px, x);
                self.audio.set_param_raw(&py, y);
                self.audio.set_param_raw(&pz, z);
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_audio_listener(
        &mut self,
        id: u32,
        member: AudioMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match member {
            AudioMember::ListenerPosX
            | AudioMember::ListenerPosY
            | AudioMember::ListenerPosZ
            | AudioMember::ListenerFwdX
            | AudioMember::ListenerFwdY
            | AudioMember::ListenerFwdZ
            | AudioMember::ListenerUpX
            | AudioMember::ListenerUpY
            | AudioMember::ListenerUpZ => {
                let l = self.audio.listener(id);
                let handle = match member {
                    AudioMember::ListenerPosX => l.position_x.clone(),
                    AudioMember::ListenerPosY => l.position_y.clone(),
                    AudioMember::ListenerPosZ => l.position_z.clone(),
                    AudioMember::ListenerFwdX => l.forward_x.clone(),
                    AudioMember::ListenerFwdY => l.forward_y.clone(),
                    AudioMember::ListenerFwdZ => l.forward_z.clone(),
                    AudioMember::ListenerUpX => l.up_x.clone(),
                    AudioMember::ListenerUpY => l.up_y.clone(),
                    _ => l.up_z.clone(),
                };
                Ok(Value::Object(handle))
            }
            AudioMember::ListenerSetPosition => {
                let x = self.finite(argument(0), "float")? as f32;
                let y = self.finite(argument(1), "float")? as f32;
                let z = self.finite(argument(2), "float")? as f32;
                let (context, px, py, pz) = {
                    let l = self.audio.listener(id);
                    (
                        l.context,
                        l.position_x.clone(),
                        l.position_y.clone(),
                        l.position_z.clone(),
                    )
                };
                self.audio.set_param_raw(&px, x);
                self.audio.set_param_raw(&py, y);
                self.audio.set_param_raw(&pz, z);
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::ListenerSetOrientation => {
                let fx = self.finite(argument(0), "float")? as f32;
                let fy = self.finite(argument(1), "float")? as f32;
                let fz = self.finite(argument(2), "float")? as f32;
                let ux = self.finite(argument(3), "float")? as f32;
                let uy = self.finite(argument(4), "float")? as f32;
                let uz = self.finite(argument(5), "float")? as f32;
                let (context, fxh, fyh, fzh, uxh, uyh, uzh) = {
                    let l = self.audio.listener(id);
                    (
                        l.context,
                        l.forward_x.clone(),
                        l.forward_y.clone(),
                        l.forward_z.clone(),
                        l.up_x.clone(),
                        l.up_y.clone(),
                        l.up_z.clone(),
                    )
                };
                self.audio.set_param_raw(&fxh, fx);
                self.audio.set_param_raw(&fyh, fy);
                self.audio.set_param_raw(&fzh, fz);
                self.audio.set_param_raw(&uxh, ux);
                self.audio.set_param_raw(&uyh, uy);
                self.audio.set_param_raw(&uzh, uz);
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn call_audio(
        &mut self,
        member: AudioMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let id = audio_id(&this).filter(|id| {
            self.audio
                .get(*id)
                .is_some_and(|object| inherits(object.class(), owner(member)))
        });
        let Some(id) = id else {
            return Err(self.type_error("Illegal invocation"));
        };
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let number = |value: f64| -> Result<Value, ScriptError> { Ok(Value::Number(value)) };
        match member {
            AudioMember::SampleRate => number(f64::from(self.audio.context(id).rate)),
            AudioMember::CurrentTime => {
                let context = self.audio.context(id);
                number(context.render.frames() as f64 / f64::from(context.rate))
            }
            AudioMember::State => Ok(Value::String(self.audio.context(id).state.into())),
            AudioMember::Destination => {
                Ok(Value::Object(self.audio.context(id).destination.clone()))
            }
            AudioMember::Listener => Ok(Value::Object(self.audio.context(id).listener.clone())),
            AudioMember::AudioWorklet => Ok(Value::Object(self.audio.context(id).worklet.clone())),
            AudioMember::CreateGain
            | AudioMember::CreateBufferSource
            | AudioMember::CreateBiquadFilter
            | AudioMember::CreateDynamicsCompressor
            | AudioMember::CreateStereoPanner
            | AudioMember::CreatePanner
            | AudioMember::CreateAnalyser
            | AudioMember::CreateConvolver
            | AudioMember::CreateWaveShaper => {
                let class = match member {
                    AudioMember::CreateGain => AudioClass::Gain,
                    AudioMember::CreateBiquadFilter => AudioClass::BiquadFilter,
                    AudioMember::CreateDynamicsCompressor => AudioClass::DynamicsCompressor,
                    AudioMember::CreateStereoPanner => AudioClass::StereoPanner,
                    AudioMember::CreatePanner => AudioClass::Panner,
                    AudioMember::CreateAnalyser => AudioClass::Analyser,
                    AudioMember::CreateConvolver => AudioClass::Convolver,
                    AudioMember::CreateWaveShaper => AudioClass::WaveShaper,
                    _ => AudioClass::BufferSource,
                };
                let prototype = self.intrinsics.audio.prototype(class);
                Ok(Value::Object(self.new_node(id, class, prototype)))
            }
            AudioMember::CreateMediaStreamDestination => {
                let prototype = self
                    .intrinsics
                    .audio
                    .prototype(AudioClass::MediaStreamDestination);
                Ok(Value::Object(
                    self.new_media_stream_destination_node(id, prototype),
                ))
            }
            AudioMember::CreateMediaElementSource => {
                let prototype = self
                    .intrinsics
                    .audio
                    .prototype(AudioClass::MediaElementSource);
                self.new_media_element_source(id, prototype, argument(0))
            }
            AudioMember::CreateDelay => {
                let max_delay = self.optional_finite(argument(0), 1.0)?;
                let prototype = self.intrinsics.audio.prototype(AudioClass::Delay);
                Ok(Value::Object(
                    self.new_delay_node(id, prototype, max_delay)?,
                ))
            }
            AudioMember::CreateBuffer => {
                let channels = to_u32(self.coerce_number(argument(0))?);
                let length = to_u32(self.coerce_number(argument(1))?);
                let rate = self.coerce_number(argument(2))?;
                let prototype = self.intrinsics.audio.prototype(AudioClass::Buffer);
                self.new_buffer(prototype, channels, length, rate)
            }
            AudioMember::DecodeAudioData => Ok(self.decode_audio(id, &arguments)),
            AudioMember::Resume | AudioMember::Suspend | AudioMember::Close => {
                Ok(self.change_context(id, member))
            }
            AudioMember::Connect => self.connect_audio(id, &arguments),
            AudioMember::Disconnect => {
                self.disconnect_audio(id, &arguments)?;
                Ok(Value::Undefined)
            }
            AudioMember::Context => {
                let context = self.audio.node(id).context;
                Ok(self
                    .event_targets
                    .get(&context)
                    .and_then(super::object::ObjectWeak::upgrade)
                    .map_or(Value::Null, Value::Object))
            }
            AudioMember::NumberOfInputs => number(match self.audio.node(id).kind {
                NodeKind::Source(_) | NodeKind::MediaElement(_) => 0.0,
                _ => 1.0,
            }),
            AudioMember::NumberOfOutputs => number(f64::from(self.node_outputs(id))),
            AudioMember::ChannelCount | AudioMember::MaxChannelCount => number(2.0),
            AudioMember::Gain => match &self.audio.node(id).kind {
                NodeKind::Gain(param) => Ok(Value::Object(param.clone())),
                _ => unreachable!("checked against the member's interface"),
            },
            AudioMember::BiquadType
            | AudioMember::SetBiquadType
            | AudioMember::BiquadFrequency
            | AudioMember::BiquadDetune
            | AudioMember::BiquadQ
            | AudioMember::BiquadGain
            | AudioMember::BiquadGetFrequencyResponse
            | AudioMember::CompressorThreshold
            | AudioMember::CompressorKnee
            | AudioMember::CompressorRatio
            | AudioMember::CompressorAttack
            | AudioMember::CompressorRelease
            | AudioMember::CompressorReduction
            | AudioMember::DelayTime
            | AudioMember::PannerPan => self.call_audio_dsp(id, member, &arguments),
            AudioMember::AnalyserFftSize
            | AudioMember::SetAnalyserFftSize
            | AudioMember::AnalyserFrequencyBinCount
            | AudioMember::AnalyserMinDecibels
            | AudioMember::SetAnalyserMinDecibels
            | AudioMember::AnalyserMaxDecibels
            | AudioMember::SetAnalyserMaxDecibels
            | AudioMember::AnalyserSmoothing
            | AudioMember::SetAnalyserSmoothing
            | AudioMember::AnalyserGetFloatFrequencyData
            | AudioMember::AnalyserGetByteFrequencyData
            | AudioMember::AnalyserGetFloatTimeDomainData
            | AudioMember::AnalyserGetByteTimeDomainData => {
                self.call_audio_analyser(id, member, &arguments)
            }
            AudioMember::ConvolverBuffer
            | AudioMember::SetConvolverBuffer
            | AudioMember::ConvolverNormalize
            | AudioMember::SetConvolverNormalize
            | AudioMember::WaveShaperCurve
            | AudioMember::SetWaveShaperCurve
            | AudioMember::WaveShaperOversample
            | AudioMember::SetWaveShaperOversample
            | AudioMember::MediaStreamDestStream
            | AudioMember::MediaElement => self.call_audio_convolver_shaper(id, member, &arguments),
            AudioMember::WorkletAddModule
            | AudioMember::WorkletParameters
            | AudioMember::WorkletPort
            | AudioMember::WorkletPortPostMessage
            | AudioMember::WorkletPortStart
            | AudioMember::WorkletPortClose => self.call_audio_worklet(id, member, &arguments),
            AudioMember::ParamValue
            | AudioMember::SetParamValue
            | AudioMember::DefaultValue
            | AudioMember::MinValue
            | AudioMember::MaxValue
            | AudioMember::ParamSetValueAtTime
            | AudioMember::ParamLinearRampToValueAtTime
            | AudioMember::ParamExponentialRampToValueAtTime
            | AudioMember::ParamSetTargetAtTime
            | AudioMember::ParamCancelScheduledValues => {
                self.call_audio_param(id, member, this, &arguments)
            }
            AudioMember::ParamMapSize
            | AudioMember::ParamMapGet
            | AudioMember::ParamMapHas
            | AudioMember::ParamMapKeys
            | AudioMember::ParamMapValues
            | AudioMember::ParamMapEntries
            | AudioMember::ParamMapForEach => {
                self.call_audio_param_map(id, member, this, &arguments)
            }
            AudioMember::ListenerPosX
            | AudioMember::ListenerPosY
            | AudioMember::ListenerPosZ
            | AudioMember::ListenerFwdX
            | AudioMember::ListenerFwdY
            | AudioMember::ListenerFwdZ
            | AudioMember::ListenerUpX
            | AudioMember::ListenerUpY
            | AudioMember::ListenerUpZ
            | AudioMember::ListenerSetPosition
            | AudioMember::ListenerSetOrientation => {
                self.call_audio_listener(id, member, &arguments)
            }
            AudioMember::SpatialPanningModel
            | AudioMember::SetSpatialPanningModel
            | AudioMember::SpatialDistanceModel
            | AudioMember::SetSpatialDistanceModel
            | AudioMember::SpatialRefDistance
            | AudioMember::SetSpatialRefDistance
            | AudioMember::SpatialMaxDistance
            | AudioMember::SetSpatialMaxDistance
            | AudioMember::SpatialRolloffFactor
            | AudioMember::SetSpatialRolloffFactor
            | AudioMember::SpatialConeInnerAngle
            | AudioMember::SetSpatialConeInnerAngle
            | AudioMember::SpatialConeOuterAngle
            | AudioMember::SetSpatialConeOuterAngle
            | AudioMember::SpatialConeOuterGain
            | AudioMember::SetSpatialConeOuterGain
            | AudioMember::SpatialPosX
            | AudioMember::SpatialPosY
            | AudioMember::SpatialPosZ
            | AudioMember::SpatialOrientX
            | AudioMember::SpatialOrientY
            | AudioMember::SpatialOrientZ
            | AudioMember::SpatialSetPosition
            | AudioMember::SpatialSetOrientation => {
                self.call_audio_spatial_panner(id, member, &arguments)
            }
            AudioMember::PlaybackRate => Ok(Value::Object(self.audio.source(id).rate.clone())),
            AudioMember::SourceDetune => Ok(Value::Object(self.audio.source(id).detune.clone())),
            AudioMember::Start => {
                let when = self.optional_finite(argument(0), 0.0)?;
                let offset = self.optional_finite(argument(1), 0.0)?;
                let duration = match argument(2) {
                    Value::Undefined => None,
                    value => Some(self.finite(value, "double")?),
                };
                if self.audio.source(id).start.is_some() {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        "Failed to execute 'start' on 'AudioBufferSourceNode': cannot call start more than once.",
                    ));
                }
                for (name, value) in [("start time", when), ("offset", offset)]
                    .into_iter()
                    .chain(duration.map(|duration| ("duration", duration)))
                {
                    if value < 0.0 {
                        return Err(self.range_error(format!(
                            "The {name} provided ({value}) is less than the minimum bound (0)."
                        )));
                    }
                }
                self.audio.source(id).start = Some((when, offset, duration));
                self.launch(id);
                Ok(Value::Undefined)
            }
            AudioMember::Stop => {
                let when = self.optional_finite(argument(0), 0.0)?;
                if self.audio.source(id).start.is_none() {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        "Failed to execute 'stop' on 'AudioBufferSourceNode': cannot call stop without calling start first.",
                    ));
                }
                if when < 0.0 {
                    return Err(self.range_error(format!(
                        "The stop time provided ({when}) is less than the minimum bound (0)."
                    )));
                }
                self.audio.source(id).stop = Some(when);
                let context = self.audio.node(id).context;
                let context = self.audio.context(context);
                let frame = (when * f64::from(context.rate)).round() as u64;
                context.render.update(id, |voice| voice.stop = Some(frame));
                Ok(Value::Undefined)
            }
            AudioMember::Buffer => Ok(self
                .audio
                .source(id)
                .buffer
                .clone()
                .map_or(Value::Null, Value::Object)),
            AudioMember::SetBuffer => {
                let buffer = match argument(0) {
                    Value::Null => None,
                    Value::Object(object)
                        if object_id(&object).is_some_and(|buffer| {
                            matches!(self.audio.get(buffer), Some(AudioObject::Buffer(_)))
                        }) =>
                    {
                        Some(object)
                    }
                    _ => {
                        return Err(self.type_error(
                            "Failed to set the 'buffer' property on 'AudioBufferSourceNode': The provided value is not of type 'AudioBuffer'.",
                        ));
                    }
                };
                let source = self.audio.source(id);
                if buffer.is_some() && source.had_buffer {
                    return Err(self.audio_error(
                        "InvalidStateError",
                        "Failed to set the 'buffer' property on 'AudioBufferSourceNode': Cannot set buffer to non-null after it has been already been set to a non-null buffer",
                    ));
                }
                source.had_buffer |= buffer.is_some();
                source.buffer = buffer;
                self.launch(id);
                Ok(Value::Undefined)
            }
            AudioMember::Loop => Ok(Value::Bool(self.audio.source(id).looped)),
            AudioMember::LoopStart => number(self.audio.source(id).loop_start),
            AudioMember::LoopEnd => number(self.audio.source(id).loop_end),
            AudioMember::SetLoop | AudioMember::SetLoopStart | AudioMember::SetLoopEnd => {
                let value = argument(0);
                let looped = value.truthy();
                let seconds = match member {
                    AudioMember::SetLoop => 0.0,
                    _ => self.finite(value, "double")?,
                };
                let source = self.audio.source(id);
                match member {
                    AudioMember::SetLoop => source.looped = looped,
                    AudioMember::SetLoopStart => source.loop_start = seconds,
                    _ => source.loop_end = seconds,
                }
                let context = self.audio.node(id).context;
                self.refresh_voices(context);
                Ok(Value::Undefined)
            }
            AudioMember::BufferRate => number(f64::from(self.audio.buffer(id).rate)),
            AudioMember::Length => number(self.audio.buffer(id).length as f64),
            AudioMember::Duration => {
                let buffer = self.audio.buffer(id);
                number(buffer.length as f64 / f64::from(buffer.rate))
            }
            AudioMember::NumberOfChannels => number(self.audio.buffer(id).channels.len() as f64),
            AudioMember::GetChannelData => {
                let channel = self.channel_index(id, argument(0))?;
                Ok(Value::TypedArray(self.audio.buffer(id).view(channel)))
            }
            AudioMember::CopyFromChannel => {
                let target = self.float32_argument(argument(0), "copyFromChannel")?;
                let channel = self.channel_index(id, argument(1))?;
                let start = self.start_index(id, argument(2))?;
                let buffer = self.audio.buffer(id);
                buffer.sync(channel);
                let samples = buffer.channels[channel].clone();
                let target = target.borrow();
                let range = super::typed::byte_range(&target);
                let mut bytes = target.buffer.borrow_mut();
                if let Some(window) = bytes.bytes.get_mut(range) {
                    write_floats(window, &samples[start..]);
                }
                Ok(Value::Undefined)
            }
            AudioMember::CopyToChannel => {
                let source = self.float32_argument(argument(0), "copyToChannel")?;
                let channel = self.channel_index(id, argument(1))?;
                let start = self.start_index(id, argument(2))?;
                let samples: Vec<f32> = {
                    let source = source.borrow();
                    let bytes = source.buffer.borrow();
                    read_floats(
                        &bytes
                            .slice(super::typed::byte_range(&source))
                            .unwrap_or_default(),
                    )
                };
                let buffer = self.audio.buffer(id);
                buffer.sync(channel);
                let mut data = buffer.channels[channel].to_vec();
                for (slot, sample) in data[start..].iter_mut().zip(&samples) {
                    *slot = *sample;
                }
                if let Some(view) = &buffer.views[channel] {
                    let view = view.borrow();
                    let range = super::typed::byte_range(&view);
                    let mut bytes = view.buffer.borrow_mut();
                    if let Some(window) = bytes.bytes.get_mut(range) {
                        write_floats(window, &data);
                    }
                }
                buffer.channels[channel] = data.into();
                Ok(Value::Undefined)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Document;

    // speakers that play only when the test pulls their frames
    #[derive(Default)]
    struct Pulled(RefCell<Option<AudioRender>>);

    struct Opened(u32);

    impl AudioOutput for Opened {
        fn sample_rate(&self) -> u32 {
            self.0
        }
    }

    impl AudioDevice for Pulled {
        fn open(
            &self,
            sample_rate: Option<u32>,
            render: AudioRender,
        ) -> Result<Box<dyn AudioOutput>, String> {
            *self.0.borrow_mut() = Some(render);
            Ok(Box::new(Opened(sample_rate.unwrap_or(48_000))))
        }
    }

    #[test]
    fn decoding_detaches_the_buffer_and_reuse_rejects_both_ways() {
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").unwrap(),
        )));
        runtime.set_audio(Some(Rc::new(Pulled::default())), None);
        runtime
            .execute(
                r#"
            const ac = new AudioContext();
            const data = new Uint8Array([0, 1, 2, 3]);
            ac.decodeAudioData(data.buffer).catch(e => console.log('decode ' + e.name));
            console.log('length ' + data.byteLength);
            ac.decodeAudioData(data.buffer, null, e => console.log('callback ' + e.name))
              .catch(e => console.log('reuse ' + e.name));
        "#,
            )
            .unwrap();
        for _ in 0..1000 {
            runtime.pump().unwrap();
            runtime.advance_time(0).unwrap();
            if runtime.logs().len() >= 4 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut logs = runtime.logs().to_vec();
        logs.sort();
        assert_eq!(
            logs,
            [
                "callback DataCloneError",
                "decode EncodingError",
                "length 0",
                "reuse DataCloneError",
            ]
        );
    }

    #[test]
    fn analysers_on_parallel_lanes_each_hear_their_own_lane() {
        let device = Rc::new(Pulled::default());
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").unwrap(),
        )));
        runtime.set_audio(Some(device.clone()), None);
        runtime
            .execute(
                r#"
                const context = new AudioContext();
                const master = context.createGain();
                master.gain.value = 0.5;
                master.connect(context.destination);
                const lanes = [0.25, 0.75].map(level => {
                    const buffer = context.createBuffer(1, 48000, 48000);
                    buffer.getChannelData(0).fill(level);
                    const source = context.createBufferSource();
                    source.buffer = buffer;
                    const gain = context.createGain();
                    const analyser = context.createAnalyser();
                    analyser.fftSize = 32;
                    source.connect(gain).connect(analyser).connect(master);
                    source.start();
                    return { gain, analyser };
                });
                const heard = () => lanes.map(({ analyser }) => {
                    const samples = new Float32Array(32);
                    analyser.getFloatTimeDomainData(samples);
                    return samples[31];
                }).join();
                "#,
            )
            .unwrap();
        let render = device.0.borrow().clone().unwrap();
        let mut out = vec![0.0; 256];
        render.render(&mut out, 2);
        assert!(out.iter().all(|sample| *sample == 0.5), "{out:?}");
        runtime
            .execute("console.log(heard()); lanes[1].gain.gain.value = 0;")
            .unwrap();
        // the change glides over one block and holds after it
        render.render(&mut out, 2);
        assert!(out[0] > 0.4 && out[254] < 0.13, "{out:?}");
        render.render(&mut out, 2);
        assert!(out.iter().all(|sample| *sample == 0.125), "{out:?}");
        runtime.execute("console.log(heard());").unwrap();
        assert_eq!(runtime.logs(), ["0.25,0.75", "0.25,0"]);
    }

    #[test]
    fn captured_media_elements_play_through_the_graph() {
        let samples = 48_000u32;
        let mut wav =
            b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\xbb\0\0\0\x77\x01\0\x02\0\x10\0data"
                .to_vec();
        wav.extend((samples * 2).to_le_bytes());
        for _ in 0..samples {
            wav.extend(16384i16.to_le_bytes());
        }
        let mut resources = ResourceBundle::default();
        resources.insert("/tone.wav", "audio/wav", wav).unwrap();
        let document = Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").unwrap(),
        ));
        let base = AppUrl::parse("https://app.ceri.invalid/").unwrap();
        let mut runtime = ScriptRuntime::with_resources(document, resources, base);
        let device = Rc::new(Pulled::default());
        runtime.set_audio(Some(device.clone()), None);
        runtime
            .execute(
                r#"
                const context = new AudioContext();
                const element = new Audio("/tone.wav");
                const node = context.createMediaElementSource(element);
                const gain = context.createGain();
                gain.gain.value = 0.5;
                node.connect(gain).connect(context.destination);
                console.log([node.numberOfInputs, node.mediaElement === element,
                    node instanceof MediaElementAudioSourceNode].join());
                try { context.createMediaElementSource(element); } catch (error) { console.log(error.name); }
                try { context.createMediaElementSource({}); } catch (error) { console.log(error.name); }
                element.play();
                "#,
            )
            .unwrap();
        assert_eq!(
            runtime.logs(),
            ["0,true,true", "InvalidStateError", "TypeError"]
        );
        let heard = |runtime: &mut ScriptRuntime, wanted: f32| {
            (0..2000).any(|_| {
                runtime.pump().unwrap();
                runtime.advance_time(1).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(1));
                // the element never opens speakers of its own, so this stays the context
                let render = device.0.borrow().clone().unwrap();
                let mut out = vec![0.0; 64];
                render.render(&mut out, 2);
                out.iter().all(|sample| (sample - wanted).abs() < 0.001)
            })
        };
        assert!(heard(&mut runtime, 0.25));
        runtime.execute("element.pause();").unwrap();
        assert!(heard(&mut runtime, 0.0));
    }

    #[test]
    fn decoded_buffers_play_through_gain_to_the_device_and_end() {
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\x10\0\0\0".to_vec();
        for _ in 0..4 {
            wav.extend(16384i16.to_le_bytes());
            wav.extend((-16384i16).to_le_bytes());
        }
        let bytes = wav.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
        let device = Rc::new(Pulled::default());
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse_markup("<p>audio</p>").expect("document should parse"),
        )));
        runtime.set_audio(Some(device.clone()), None);
        runtime
            .execute(&format!(
                r#"
                const context = new AudioContext();
                const master = context.createGain();
                console.log(master.connect(context.destination) === context.destination);
                master.gain.value = 0.5;
                context.onstatechange = () => console.log("statechange " + context.state);
                console.log([context.state, context.sampleRate, context.destination.numberOfInputs,
                    master.gain.defaultValue, master.context === context, String(context),
                    context instanceof BaseAudioContext, master instanceof AudioNode].join());
                context.decodeAudioData(new Uint8Array([{bytes}]).buffer).then(buffer => {{
                    (() => {{
                        const data = buffer.getChannelData(0);
                        console.log(["decoded", buffer.numberOfChannels, buffer.length, buffer.sampleRate,
                            buffer.duration, data[1], data === buffer.getChannelData(0)].join());
                        data[0] = 1;
                    }})();
                    const source = context.createBufferSource();
                    source.buffer = buffer;
                    source.connect(master);
                    source.onended = () => {{
                        console.log("ended " + Math.round(context.currentTime * 48000));
                        context.close().then(() => console.log("closed " + context.state));
                    }};
                    source.start(0, 0);
                    try {{ source.start(); }} catch (error) {{ console.log(error.name); }}
                    try {{ source.buffer = buffer; }} catch (error) {{ console.log(error.name); }}
                }});
                context.decodeAudioData(new ArrayBuffer(4)).catch(error => console.log("failed " + error.name));
                try {{ context.createBuffer(0, 1, 48000); }} catch (error) {{ console.log(error.name); }}
                try {{ new GainNode({{}}); }} catch (error) {{ console.log(error.name); }}
                "#
            ))
            .expect("audio script should run");
        for _ in 0..5000 {
            runtime.pump().expect("audio pump should run");
            if runtime.logs().len() >= 8 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // the two decodes settle in whichever order their threads finish
        let failed = runtime
            .logs()
            .iter()
            .position(|line| line == "failed EncodingError")
            .expect("the bad buffer should fail to decode");
        let mut logs = runtime.logs()[..8].to_vec();
        logs.remove(failed);
        assert_eq!(
            logs,
            [
                "true",
                "running,48000,1,1,true,[object AudioContext],true,true",
                "NotSupportedError",
                "TypeError",
                "decoded,2,4,48000,0.00008333333333333333,0.5,true",
                "InvalidStateError",
                "InvalidStateError",
            ]
        );
        let render = device
            .0
            .borrow()
            .clone()
            .expect("the context should open the device");
        let mut out = vec![0.0; 12];
        render.render(&mut out, 2);
        assert_eq!(
            out,
            [
                0.5, -0.25, 0.25, -0.25, 0.25, -0.25, 0.25, -0.25, 0.0, 0.0, 0.0, 0.0
            ]
        );
        runtime.pump().expect("audio pump should run");
        runtime.advance_time(0).expect("tasks should run");
        assert_eq!(
            runtime.logs()[8..],
            ["ended 6", "closed closed", "statechange closed"]
        );
        let views = runtime
            .audio
            .objects
            .values()
            .filter_map(|object| match object {
                AudioObject::Buffer(buffer) => Some(buffer.views.iter().flatten().count()),
                _ => None,
            });
        assert_eq!(
            views.sum::<usize>(),
            0,
            "channel views go once script lets go"
        );
    }

    #[test]
    fn worklet_host_drop_exits_promptly_when_queue_is_full_or_idle() {
        // full queue with an extra live tx clone must not deadlock join
        let host = WorkletHost::spawn(48_000).expect("spawn full-queue host");
        let held_tx = host.tx.clone();
        let (busy_tx, _busy_rx) = channel();
        let _ = host.tx.try_send(WorkletCommand::AddModule {
            source: "let s = 0; for (let i = 0; i < 200000; i++) s += i;".to_string(),
            reply: busy_tx,
        });
        let mut hit_full = false;
        for id in 0..1024u64 {
            match host.tx.try_send(WorkletCommand::PostToProcessor {
                id,
                message: CloneValue::Undefined,
            }) {
                Ok(()) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    hit_full = true;
                    break;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    panic!("worklet thread disconnected unexpectedly");
                }
            }
        }
        assert!(hit_full, "expected bounded worklet channel to fill");
        let (done_tx, done_rx) = channel();
        let dropper = std::thread::spawn(move || {
            drop(host);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("full-queue WorkletHost::drop must not deadlock");
        dropper.join().expect("dropper thread");
        drop(held_tx);

        // idle worker parked in recv with an extra live tx clone must also exit promptly
        let idle = WorkletHost::spawn(48_000).expect("spawn idle host");
        let idle_tx = idle.tx.clone();
        let (ack_tx, ack_rx) = channel();
        idle.tx
            .send(WorkletCommand::AddModule {
                source: String::new(),
                reply: ack_tx,
            })
            .expect("send addModule");
        ack_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("addModule reply")
            .expect("empty module succeeds");
        let (done_tx, done_rx) = channel();
        let dropper = std::thread::spawn(move || {
            drop(idle);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("idle WorkletHost::drop must not deadlock");
        dropper.join().expect("idle dropper thread");
        drop(idle_tx);
    }
}
