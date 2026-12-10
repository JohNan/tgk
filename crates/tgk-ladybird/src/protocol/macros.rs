//! Declarative macros for defining wire protocol types once.
//!
//! Each macro generates the Rust type, its [`Wire`](crate::protocol::wire::Wire) encoder and
//! decoder, and the static schema used by `cargo xtask gen-host-protocol` to generate C++.

/// Defines a wire struct whose fields are serialized sequentially.
macro_rules! wire_struct {
    (
        $(#[doc = $doc:literal])*
        pub struct $name:ident {
            $(
                $(#[doc = $field_doc:literal])*
                pub $field:ident: $ty:ty
            ),* $(,)?
        }
    ) => {
        $(#[doc = $doc])*
        #[derive(Debug, Clone, PartialEq)]
        pub struct $name {
            $(
                $(#[doc = $field_doc])*
                pub $field: $ty,
            )*
        }

        impl $crate::protocol::wire::Wire for $name {
            const TYPE: $crate::protocol::wire::Type = $crate::protocol::wire::Type::Struct(
                &$crate::protocol::wire::StructSchema {
                    name: stringify!($name),
                    docs: &[$($doc),*],
                    fields: &[
                        $(
                            $crate::protocol::wire::FieldSchema {
                                name: stringify!($field),
                                docs: &[$($field_doc),*],
                                ty: &<$ty as $crate::protocol::wire::Wire>::TYPE,
                            },
                        )*
                    ],
                },
            );
            const MIN_LEN: usize = 0 $(+ <$ty as $crate::protocol::wire::Wire>::MIN_LEN)*;

            fn encode(&self, out: &mut Vec<u8>) {
                $($crate::protocol::wire::Wire::encode(&self.$field, out);)*
            }

            fn decode(
                reader: &mut $crate::protocol::wire::Reader<'_>,
            ) -> Result<Self, $crate::protocol::wire::DecodeError> {
                Ok(Self {
                    $($field: $crate::protocol::wire::Wire::decode(reader)?,)*
                })
            }
        }
    };
}

/// Defines a `u8`-backed wire enum.
macro_rules! wire_enum {
    (
        $(#[doc = $doc:literal])*
        pub enum $name:ident {
            $(
                $(#[doc = $variant_doc:literal])*
                $variant:ident = $value:literal
            ),* $(,)?
        }
    ) => {
        $(#[doc = $doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum $name {
            $(
                $(#[doc = $variant_doc])*
                $variant = $value,
            )*
        }

        impl $crate::protocol::wire::Wire for $name {
            const TYPE: $crate::protocol::wire::Type = $crate::protocol::wire::Type::Enum(
                &$crate::protocol::wire::EnumSchema {
                    name: stringify!($name),
                    docs: &[$($doc),*],
                    variants: &[
                        $(
                            $crate::protocol::wire::VariantSchema {
                                name: stringify!($variant),
                                docs: &[$($variant_doc),*],
                                value: $value,
                            },
                        )*
                    ],
                },
            );
            const MIN_LEN: usize = 1;

            fn encode(&self, out: &mut Vec<u8>) {
                out.push(*self as u8);
            }

            fn decode(
                reader: &mut $crate::protocol::wire::Reader<'_>,
            ) -> Result<Self, $crate::protocol::wire::DecodeError> {
                match <u8 as $crate::protocol::wire::Wire>::decode(reader)? {
                    $($value => Ok(Self::$variant),)*
                    value => Err($crate::protocol::wire::DecodeError::InvalidEnum {
                        name: stringify!($name),
                        value,
                    }),
                }
            }
        }
    };
}

/// Defines one direction of protocol messages: a struct per message and a wrapper enum with
/// framing, encoding, decoding, and schema metadata.
macro_rules! messages {
    (
        $(#[doc = $doc:literal])*
        pub enum $direction:ident {
            $(
                $(#[doc = $message_doc:literal])*
                $code:literal => $message:ident {
                    $(
                        $(#[doc = $field_doc:literal])*
                        $field:ident: $ty:ty
                    ),* $(,)?
                }
            ),* $(,)?
        }
    ) => {
        $(
            $(#[doc = $message_doc])*
            #[derive(Debug, Clone, PartialEq)]
            pub struct $message {
                $(
                    $(#[doc = $field_doc])*
                    pub $field: $ty,
                )*
            }

            impl $message {
                /// Wire type code identifying this message.
                pub const CODE: u16 = $code;
            }

            impl From<$message> for $direction {
                fn from(message: $message) -> Self {
                    Self::$message(message)
                }
            }
        )*

        $(#[doc = $doc])*
        #[derive(Debug, Clone, PartialEq)]
        pub enum $direction {
            $(
                $(#[doc = $message_doc])*
                $message($message),
            )*
        }

        impl $direction {
            /// Static message schema used to generate the C++ host protocol header.
            pub const SCHEMA: $crate::protocol::wire::DirectionSchema =
                $crate::protocol::wire::DirectionSchema {
                    name: stringify!($direction),
                    docs: &[$($doc),*],
                    messages: &[
                        $(
                            $crate::protocol::wire::MessageSchema {
                                code: $code,
                                name: stringify!($message),
                                docs: &[$($message_doc),*],
                                fields: &[
                                    $(
                                        $crate::protocol::wire::FieldSchema {
                                            name: stringify!($field),
                                            docs: &[$($field_doc),*],
                                            ty: &<$ty as $crate::protocol::wire::Wire>::TYPE,
                                        },
                                    )*
                                ],
                            },
                        )*
                    ],
                };

            /// Returns this message's wire type code.
            #[must_use]
            pub fn code(&self) -> u16 {
                match self {
                    $(Self::$message(_) => $code,)*
                }
            }

            /// Returns this message's variant name.
            #[must_use]
            pub fn name(&self) -> &'static str {
                match self {
                    $(Self::$message(_) => stringify!($message),)*
                }
            }

            /// Encodes and appends this message (including its 6-byte frame header) to `out`.
            ///
            /// # Errors
            ///
            /// Returns [`TooLarge`](crate::protocol::TooLarge) if the message exceeds
            /// [`MAX_MESSAGE_LEN`](crate::protocol::MAX_MESSAGE_LEN), leaving `out` unchanged.
            pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), $crate::protocol::TooLarge> {
                let start = out.len();
                out.extend_from_slice(&[0; 4]);
                $crate::protocol::wire::Wire::encode(&self.code(), out);
                match self {
                    $(
                        #[allow(unused_variables, reason = "messages without fields")]
                        Self::$message($message { $($field),* }) => {
                            $($crate::protocol::wire::Wire::encode($field, out);)*
                        }
                    )*
                }
                $crate::protocol::finish_frame(out, start)
            }

            /// Decodes a message with type `code` from its field bytes `payload`.
            ///
            /// # Errors
            ///
            /// Returns an error if `code` is unknown or `payload` does not match the message's
            /// exact wire layout.
            pub fn decode(
                code: u16,
                payload: &[u8],
            ) -> Result<Self, $crate::protocol::wire::DecodeError> {
                #[allow(unused_mut, reason = "messages without fields")]
                let mut reader = $crate::protocol::wire::Reader::new(payload);
                let message = match code {
                    $(
                        $code => Self::$message($message {
                            $($field: $crate::protocol::wire::Wire::decode(&mut reader)?,)*
                        }),
                    )*
                    other => return Err($crate::protocol::wire::DecodeError::UnknownType(other)),
                };
                reader.finish()?;
                Ok(message)
            }
        }
    };
}
