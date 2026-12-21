//! Outbound commands.

use crate::{
  address::Address,
  clock::{GetDateTime, SetDateTime},
  config::{GetCircuitConfig, GetCustomName},
  frame::Payload,
  message::Message,
  status::{CircuitId, ControllerStatus},
};

/// An outbound request to the controller that expects an acknowledgement.
///
/// Implementors describe *what* to send and *how to recognise success*. [`crate::Link`] handles
/// queuing, timing, retries and the bus address.
pub trait Command {
  /// The A5 action byte.
  const ACTION: u8;
  /// Writes the payload.
  fn payload(&self) -> Payload;
  /// Retries after the first attempt. Default 3, same as nodejs-poolController.
  fn retries(&self) -> u8 {
    3
  }
  /// Time to wait for the ACK before retrying. Default 1000 ms.
  fn timeout_ms(&self) -> u32 {
    1000
  }
  /// Whether `msg` completes this command. The default accepts
  /// `Ack { from: CONTROLLER, to: our_addr, acked_action: Self::ACTION }`.
  fn is_response(&self, msg: &Message, our_addr: Address) -> bool {
    matches!(msg, Message::Ack(ack)
      if ack.from == Address::CONTROLLER && ack.to == our_addr && ack.acked_action == Self::ACTION)
  }
}

/// Turns a circuit on or off (action 134, payload `[id, 0|1]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetCircuit {
  /// Circuit to switch.
  pub circuit: CircuitId,
  /// Desired state.
  pub on: bool,
}

impl Command for SetCircuit {
  const ACTION: u8 = 134;

  fn payload(&self) -> Payload {
    // Cannot fail: 2 bytes fit in the payload capacity.
    Payload::from_slice(&[self.circuit.0, self.on as u8]).unwrap_or_default()
  }
}

impl SetCircuit {
  /// Applies the shared-body quirk: if Spa is on and Pool is being turned on, the panel ignores
  /// it, so we send "Spa off" instead (same result). Needs the latest status.
  pub fn adjusted_for(self, status: &ControllerStatus) -> SetCircuit {
    if self.circuit == CircuitId::POOL && self.on && status.circuits.is_on(CircuitId::SPA) {
      SetCircuit { circuit: CircuitId::SPA, on: false }
    } else {
      self
    }
  }
}

/// Type-erased command stored in the link queue (so the queue can hold different command types).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnyCommand {
  /// [`SetCircuit`].
  SetCircuit(SetCircuit),
  /// [`GetCircuitConfig`].
  GetCircuitConfig(GetCircuitConfig),
  /// [`GetCustomName`].
  GetCustomName(GetCustomName),
  /// [`GetDateTime`].
  GetDateTime(GetDateTime),
  /// [`SetDateTime`].
  SetDateTime(SetDateTime),
}

/// Calls `$body` with the inner command bound to `$c`.
macro_rules! dispatch {
  ($self:expr, $c:ident => $body:expr) => {
    match $self {
      AnyCommand::SetCircuit($c) => $body,
      AnyCommand::GetCircuitConfig($c) => $body,
      AnyCommand::GetCustomName($c) => $body,
      AnyCommand::GetDateTime($c) => $body,
      AnyCommand::SetDateTime($c) => $body,
    }
  };
}

impl AnyCommand {
  /// The inner command's [`Command::ACTION`].
  pub fn action(&self) -> u8 {
    match self {
      AnyCommand::SetCircuit(_) => SetCircuit::ACTION,
      AnyCommand::GetCircuitConfig(_) => GetCircuitConfig::ACTION,
      AnyCommand::GetCustomName(_) => GetCustomName::ACTION,
      AnyCommand::GetDateTime(_) => GetDateTime::ACTION,
      AnyCommand::SetDateTime(_) => SetDateTime::ACTION,
    }
  }

  /// The inner command's [`Command::payload`].
  pub fn payload(&self) -> Payload {
    dispatch!(self, c => c.payload())
  }

  /// The inner command's [`Command::retries`].
  pub fn retries(&self) -> u8 {
    dispatch!(self, c => c.retries())
  }

  /// The inner command's [`Command::timeout_ms`].
  pub fn timeout_ms(&self) -> u32 {
    dispatch!(self, c => c.timeout_ms())
  }

  /// The inner command's [`Command::is_response`].
  pub fn is_response(&self, msg: &Message, our_addr: Address) -> bool {
    dispatch!(self, c => c.is_response(msg, our_addr))
  }
}

impl From<SetCircuit> for AnyCommand {
  fn from(c: SetCircuit) -> Self {
    AnyCommand::SetCircuit(c)
  }
}

impl From<GetCircuitConfig> for AnyCommand {
  fn from(c: GetCircuitConfig) -> Self {
    AnyCommand::GetCircuitConfig(c)
  }
}

impl From<GetCustomName> for AnyCommand {
  fn from(c: GetCustomName) -> Self {
    AnyCommand::GetCustomName(c)
  }
}

impl From<GetDateTime> for AnyCommand {
  fn from(c: GetDateTime) -> Self {
    AnyCommand::GetDateTime(c)
  }
}

impl From<SetDateTime> for AnyCommand {
  fn from(c: SetDateTime) -> Self {
    AnyCommand::SetDateTime(c)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{
    message::Ack,
    status::{CircuitSet, HeatStatus, PanelMode, TempUnits, Temperature},
  };

  fn status(circuits: CircuitSet) -> ControllerStatus {
    let t = Temperature { value: 0, units: TempUnits::Fahrenheit };
    ControllerStatus {
      hour: 0,
      minute: 0,
      circuits,
      mode: PanelMode::default(),
      units: TempUnits::Fahrenheit,
      water: t,
      spa_water: t,
      air: t,
      solar: t,
      pool_heat: HeatStatus::Off,
      spa_heat: HeatStatus::Off,
      heat_mode: 0,
      delay: 0,
      valve: 0,
    }
  }

  #[test]
  fn payload() {
    let c = SetCircuit { circuit: CircuitId(2), on: true };
    assert_eq!(&c.payload()[..], &[2, 1]);
    assert_eq!(&SetCircuit { on: false, ..c }.payload()[..], &[2, 0]);
  }

  #[test]
  fn response_matching() {
    let c = SetCircuit { circuit: CircuitId(2), on: true };
    let ok = Message::Ack(Ack { from: Address::CONTROLLER, to: Address(33), acked_action: 134 });
    assert!(c.is_response(&ok, Address(33)));
    assert!(!c.is_response(&ok, Address(32)));
    let other_action =
      Message::Ack(Ack { from: Address::CONTROLLER, to: Address(33), acked_action: 109 });
    assert!(!c.is_response(&other_action, Address(33)));
    let from_pump = Message::Ack(Ack { from: Address(96), to: Address(33), acked_action: 134 });
    assert!(!c.is_response(&from_pump, Address(33)));
  }

  #[test]
  fn pool_spa_quirk() {
    let spa_on = status(CircuitSet::from_bitmap([0b0000_0001, 0, 0, 0, 0]));
    let pool_on = SetCircuit { circuit: CircuitId::POOL, on: true };
    assert_eq!(pool_on.adjusted_for(&spa_on), SetCircuit { circuit: CircuitId::SPA, on: false });
    let spa_off = status(CircuitSet::default());
    assert_eq!(pool_on.adjusted_for(&spa_off), pool_on);
    let light = SetCircuit { circuit: CircuitId(2), on: true };
    assert_eq!(light.adjusted_for(&spa_on), light);
  }
}
