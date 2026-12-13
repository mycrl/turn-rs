pub mod attributes;
pub mod methods;

use super::{
    Attributes, Error,
    crypto::{Password, fingerprint, hmac_sha1, hmac_sha256},
    message::{
        attributes::{Attribute, AttributeType},
        methods::Method,
    },
};

use bytes::{BufMut, BytesMut};

static MAGIC_COOKIE: u32 = 0x2112A442;

pub struct MessageEncoder<'a> {
    transaction_id: &'a [u8],
    bytes: &'a mut BytesMut,
}

impl<'a> MessageEncoder<'a> {
    pub fn new(method: Method, transaction_id: &'a [u8], bytes: &'a mut BytesMut) -> Self {
        let transaction_id_len = transaction_id.len();

        assert!(
            transaction_id_len == 12 || transaction_id_len == 16,
            "Invalid transaction ID"
        );

        bytes.clear();
        bytes.put_u16(method.into());
        bytes.put_u16(0);

        if transaction_id_len == 12 {
            bytes.put_u32(MAGIC_COOKIE);
        }

        bytes.put_slice(transaction_id);

        Self {
            bytes,
            transaction_id,
        }
    }

    /// rely on old message to create new message.
    ///
    /// # Test
    ///
    /// ```
    /// use bytes::BytesMut;
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer = [
    ///     0x00u8, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49,
    ///     0x42, 0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let mut attributes = Attributes::default();
    /// let mut buf = BytesMut::new();
    /// let old = Message::decode(&buffer[..], &mut attributes).unwrap();
    /// MessageEncoder::extend(Method::Binding(MethodType::Request), &old, &mut buf);
    ///
    /// assert_eq!(&buf[..], &buffer[..]);
    /// ```
    pub fn extend(method: Method, message: &Message<'a>, bytes: &'a mut BytesMut) -> Self {
        let transaction_id = message.transaction_id();
        let transaction_id_len = transaction_id.len();

        assert!(
            transaction_id_len == 12 || transaction_id_len == 16,
            "Invalid transaction ID"
        );

        bytes.clear();
        bytes.put_u16(method.into());
        bytes.put_u16(0);

        if transaction_id_len == 12 {
            bytes.put_u32(MAGIC_COOKIE);
        }

        bytes.put_slice(transaction_id);

        Self {
            bytes,
            transaction_id,
        }
    }

    /// append attribute.
    ///
    /// append attribute to message attribute list.
    ///
    /// # Test
    ///
    /// ```
    /// use bytes::BytesMut;
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::attributes::*;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer = [
    ///     0x00u8, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49,
    ///     0x42, 0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let new_buf = [
    ///     0x00u8, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49,
    ///     0x42, 0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b, 0x00, 0x06, 0x00,
    ///     0x05, 0x70, 0x61, 0x6e, 0x64, 0x61, 0x00, 0x00, 0x00,
    /// ];
    ///
    /// let mut buf = BytesMut::new();
    /// let mut attributes = Attributes::default();
    /// let old = Message::decode(&buffer[..], &mut attributes).unwrap();
    /// let mut message =
    ///     MessageEncoder::extend(Method::Binding(MethodType::Request), &old, &mut buf);
    ///
    /// message.append::<UserName>("panda");
    ///
    /// assert_eq!(&new_buf[..], &buf[..]);
    /// ```
    pub fn append<'c, T: Attribute<'c>>(&'c mut self, value: T::Item) {
        self.bytes.put_u16(T::TYPE as u16);

        // record the current position,
        // and then advance the internal cursor 2 bytes,
        // here is to reserve the position.
        let os = self.bytes.len();
        unsafe { self.bytes.advance_mut(2) }
        T::serialize(value, self.bytes, self.transaction_id);

        // compute write index,
        // back to source index write size.
        let size = self.bytes.len() - os - 2;
        let size_buf = (size as u16).to_be_bytes();
        self.bytes[os] = size_buf[0];
        self.bytes[os + 1] = size_buf[1];

        // if you need to padding,
        // padding in the zero bytes.
        let psize = alignment_32(size);
        if psize > 0 {
            self.bytes.put(&[0u8; 10][0..psize]);
        }
    }

    /// try decoder bytes as message.
    ///
    /// # Test
    ///
    /// ```
    /// use bytes::BytesMut;
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer = [
    ///     0x00u8, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49,
    ///     0x42, 0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let result = [
    ///     0, 1, 0, 32, 33, 18, 164, 66, 114, 109, 73, 66, 114, 82, 100, 72, 87,
    ///     98, 75, 43, 0, 8, 0, 20, 69, 14, 110, 68, 82, 30, 232, 222, 44, 240,
    ///     250, 182, 156, 92, 25, 23, 152, 198, 217, 222, 128, 40, 0, 4, 74, 165,
    ///     171, 86,
    /// ];
    ///
    /// let mut attributes = Attributes::default();
    /// let mut buf = BytesMut::with_capacity(1280);
    /// let old = Message::decode(&buffer[..], &mut attributes).unwrap();
    /// let mut message =
    ///     MessageEncoder::extend(Method::Binding(MethodType::Request), &old, &mut buf);
    ///
    /// message
    ///     .flush(Some(&turn_server::codec::crypto::generate_password(
    ///         "panda",
    ///         "panda",
    ///         "raspberry",
    ///         turn_server::codec::message::attributes::PasswordAlgorithm::Md5,
    ///     )))
    ///     .unwrap();
    ///
    /// assert_eq!(&buf[..], &result);
    /// ```
    pub fn flush(&mut self, password: Option<&Password>) -> Result<(), Error> {
        // The length field is 16 bits; refuse rather than write a truncated length.
        let trailer = match password {
            Some(Password::Md5(_)) => 24 + 8,
            Some(Password::Sha256(_)) => 36 + 8,
            None => 0,
        };

        if self.bytes.len() - 20 + trailer > u16::MAX as usize {
            return Err(Error::InvalidInput);
        }

        // write attribute list size.
        self.set_len(self.bytes.len() - 20);

        // if need message integrity?
        if let Some(it) = password {
            self.verify(it)?;
        }

        Ok(())
    }

    /// append MessageIntegrity attribute.
    ///
    /// add the `MessageIntegrity` attribute to the stun message
    /// and serialize the message into a buffer.
    ///
    /// # Test
    ///
    /// ```
    /// use bytes::BytesMut;
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer = [
    ///     0x00u8, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49,
    ///     0x42, 0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let result = [
    ///     0, 1, 0, 32, 33, 18, 164, 66, 114, 109, 73, 66, 114, 82, 100, 72, 87,
    ///     98, 75, 43, 0, 8, 0, 20, 69, 14, 110, 68, 82, 30, 232, 222, 44, 240,
    ///     250, 182, 156, 92, 25, 23, 152, 198, 217, 222, 128, 40, 0, 4, 74, 165,
    ///     171, 86,
    /// ];
    ///
    /// let mut attributes = Attributes::default();
    /// let mut buf = BytesMut::from(&buffer[..]);
    /// let old = Message::decode(&buffer[..], &mut attributes).unwrap();
    /// let mut message =
    ///     MessageEncoder::extend(Method::Binding(MethodType::Request), &old, &mut buf);
    ///
    /// message
    ///     .flush(Some(&turn_server::codec::crypto::generate_password(
    ///         "panda",
    ///         "panda",
    ///         "raspberry",
    ///         turn_server::codec::message::attributes::PasswordAlgorithm::Md5,
    ///     )))
    ///     .unwrap();
    ///
    /// assert_eq!(&buf[..], &result);
    /// ```
    fn verify(&mut self, password: &Password) -> Result<(), Error> {
        assert!(self.bytes.len() >= 20);

        // An MD5 key signs with MESSAGE-INTEGRITY, a SHA-256 key with MESSAGE-INTEGRITY-SHA256.
        let (kind, size) = match password {
            Password::Md5(_) => (AttributeType::MessageIntegrity, 20),
            Password::Sha256(_) => (AttributeType::MessageIntegritySha256, 32),
        };

        // The length covers the integrity attribute while it is computed.
        let body = self.bytes.len() - 20;
        self.set_len(body + 4 + size);

        {
            let sha1;
            let sha256;
            let hmac: &[u8] = match password {
                Password::Md5(_) => {
                    sha1 = hmac_sha1(password, &[self.bytes]);
                    &sha1
                }
                Password::Sha256(_) => {
                    sha256 = hmac_sha256(password, &[self.bytes]);
                    &sha256
                }
            };

            self.bytes.put_u16(kind as u16);
            self.bytes.put_u16(size as u16);
            self.bytes.put(hmac);
        }

        // compute new size,
        // new size include the Fingerprint attribute size.
        self.set_len(body + 4 + size + 8);

        // CRC Fingerprint
        let fingerprint = fingerprint(self.bytes);
        self.bytes.put_u16(AttributeType::Fingerprint as u16);
        self.bytes.put_u16(4);
        self.bytes.put_u32(fingerprint);

        Ok(())
    }

    // set stun message header size.
    fn set_len(&mut self, len: usize) {
        self.bytes[2..4].copy_from_slice((len as u16).to_be_bytes().as_slice());
    }
}

pub struct Message<'a> {
    /// message method.
    method: Method,
    /// message source bytes.
    bytes: &'a [u8],
    /// message transaction id, maybe 128 bit or 96 bit
    transaction_id: &'a [u8],
    // message attribute list.
    attributes: &'a Attributes,
}

impl<'a> Message<'a> {
    /// message method.
    #[inline]
    pub fn method(&self) -> Method {
        self.method
    }

    /// message transaction id.
    #[inline]
    pub fn transaction_id(&self) -> &'a [u8] {
        self.transaction_id
    }

    /// get attribute.
    ///
    /// get attribute from message attribute list.
    ///
    /// # Test
    ///
    /// ```
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::attributes::*;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer = [
    ///     0x00u8, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49,
    ///     0x42, 0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let mut attributes = Attributes::default();
    /// let message = Message::decode(&buffer[..], &mut attributes).unwrap();
    ///
    /// assert!(message.get::<UserName>().is_none());
    /// ```
    pub fn get<T: Attribute<'a>>(&self) -> Option<T::Item> {
        let range = self.attributes.get(&T::TYPE)?;
        T::deserialize(&self.bytes[range], self.transaction_id()).ok()
    }

    /// get attribute for type.
    ///
    /// get attribute from message attribute list.
    ///
    /// # Test
    ///
    /// ```
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::attributes::*;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer = [
    ///     0x00u8, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49,
    ///     0x42, 0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let mut attributes = Attributes::default();
    /// let message = Message::decode(&buffer[..], &mut attributes).unwrap();
    ///
    /// assert!(message.get_for_type(AttributeType::UserName).is_none());
    /// ```
    pub fn get_for_type(&self, attr_type: AttributeType) -> Option<&'a [u8]> {
        let range = self.attributes.get(&attr_type)?;
        Some(&self.bytes[range])
    }

    /// Gets all the values of an attribute from a list.
    ///
    /// Normally a stun message can have multiple attributes with the same name,
    /// and this function will all the values of the current attribute.
    ///
    /// # Test
    ///
    /// ```
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::attributes::*;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer = [
    ///     0x00u8, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49,
    ///     0x42, 0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let mut attributes = Attributes::default();
    /// let message = Message::decode(&buffer[..], &mut attributes).unwrap();
    ///
    /// assert_eq!(message.get_all::<UserName>().next(), None);
    /// ```
    /// Comprehension-required attributes the server does not implement (RFC 8489 §15).
    pub fn unknown_attributes(&self) -> &[u16] {
        self.attributes.unknown()
    }

    pub fn get_all<T: Attribute<'a>>(&self) -> impl Iterator<Item = T::Item> {
        self.attributes
            .get_all(&T::TYPE)
            .map(|it| T::deserialize(&self.bytes[it.clone()], self.transaction_id()))
            .filter(|it| it.is_ok())
            .flatten()
    }

    /// check MessageRefIntegrity attribute.
    ///
    /// return whether the `MessageRefIntegrity` attribute contained in the message
    /// can pass the check.
    ///
    ///
    /// # Test
    ///
    /// ```
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer = [
    ///     0x00u8, 0x03, 0x00, 0x50, 0x21, 0x12, 0xa4, 0x42, 0x64, 0x4f, 0x5a,
    ///     0x78, 0x6a, 0x56, 0x33, 0x62, 0x4b, 0x52, 0x33, 0x31, 0x00, 0x19, 0x00,
    ///     0x04, 0x11, 0x00, 0x00, 0x00, 0x00, 0x06, 0x00, 0x05, 0x70, 0x61, 0x6e,
    ///     0x64, 0x61, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x09, 0x72, 0x61, 0x73,
    ///     0x70, 0x62, 0x65, 0x72, 0x72, 0x79, 0x00, 0x00, 0x00, 0x00, 0x15, 0x00,
    ///     0x10, 0x31, 0x63, 0x31, 0x33, 0x64, 0x32, 0x62, 0x32, 0x34, 0x35, 0x62,
    ///     0x33, 0x61, 0x37, 0x33, 0x34, 0x00, 0x08, 0x00, 0x14, 0xd6, 0x78, 0x26,
    ///     0x99, 0x0e, 0x15, 0x56, 0x15, 0xe5, 0xf4, 0x24, 0x74, 0xe2, 0x3c, 0x26,
    ///     0xc5, 0xb1, 0x03, 0xb2, 0x6d,
    /// ];
    ///
    /// let mut attributes = Attributes::default();
    /// let message = Message::decode(&buffer[..], &mut attributes).unwrap();
    /// let result = message
    ///     .verify(&turn_server::codec::crypto::generate_password(
    ///         "panda",
    ///         "panda",
    ///         "raspberry",
    ///         turn_server::codec::message::attributes::PasswordAlgorithm::Md5,
    ///     ))
    ///     .is_ok();
    ///
    /// assert!(result);
    /// ```
    pub fn verify(&self, password: &Password) -> Result<(), Error> {
        // MESSAGE-INTEGRITY-SHA256 wins when both are present (RFC 8489 §9.2.4).
        let (range, sha256) = match self.attributes.get(&AttributeType::MessageIntegritySha256) {
            Some(range) => (range, true),
            None => (
                self.attributes
                    .get(&AttributeType::MessageIntegrity)
                    .ok_or(Error::NotFoundIntegrity)?,
                false,
            ),
        };

        // The HMAC covers the message up to the integrity attribute, with the length field
        // ending at that attribute.
        let start = range.start - 4;
        let size_buf = ((range.end - 20) as u16).to_be_bytes();
        let body = [&self.bytes[0..2], &size_buf, &self.bytes[4..start]];
        let integrity = &self.bytes[range];

        // digest the message buffer.
        {
            let sha1;
            let sha256_hmac;
            let expected: &[u8] = if sha256 {
                // A truncated MESSAGE-INTEGRITY-SHA256 keeps at least 16 bytes, in 4-byte steps.
                if integrity.len() < 16 || integrity.len() > 32 || integrity.len() % 4 != 0 {
                    return Err(Error::IntegrityFailed);
                }

                sha256_hmac = hmac_sha256(password, &body);
                &sha256_hmac[..integrity.len()]
            } else {
                sha1 = hmac_sha1(password, &body);
                &sha1
            };

            // Compare local and original attribute in constant time.
            if integrity.len() != expected.len()
                || integrity
                    .iter()
                    .zip(expected.iter())
                    .fold(0, |acc, (a, b)| acc | (a ^ b))
                    != 0
            {
                return Err(Error::IntegrityFailed);
            }
        }

        Ok(())
    }

    /// # Test
    ///
    /// ```
    /// use std::convert::TryFrom;
    /// use turn_server::codec::message::attributes::*;
    /// use turn_server::codec::message::methods::*;
    /// use turn_server::codec::message::*;
    /// use turn_server::codec::*;
    ///
    /// let buffer: [u8; 20] = [
    ///     0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49, 0x42,
    ///     0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let mut attributes = Attributes::default();
    /// let message = Message::decode(&buffer[..], &mut attributes).unwrap();
    ///
    /// assert_eq!(
    ///     message.method(),
    ///     Method::Binding(MethodType::Request)
    /// );
    ///
    /// assert!(message.get::<UserName>().is_none());
    /// ```
    pub fn decode(bytes: &'a [u8], attributes: &'a mut Attributes) -> Result<Self, Error> {
        let len = bytes.len();

        // There must be at least a complete header.
        if len < 20 {
            return Err(Error::InvalidInput);
        }

        let method = Method::try_from(u16::from_be_bytes(bytes[..2].try_into()?))?;

        // First check whether the message length is valid. Here, the length needs
        // to add the 20 bytes of the header, because the length field here does
        // not include the header length.
        let body = u16::from_be_bytes(bytes[2..4].try_into()?) as usize;
        if len < body + 20 || !body.is_multiple_of(4) {
            return Err(Error::InvalidInput);
        }

        // Attributes end at the declared length; bytes after it are not part of the message.
        let len = body + 20;

        // Check whether the magic number is the same.
        let transaction_id = if bytes[4..8] != MAGIC_COOKIE.to_be_bytes() {
            // RFC 3489, not magic cookie
            &bytes[4..20]
        } else {
            &bytes[8..20]
        };

        let mut find_integrity = false;
        let mut offset = 20;

        loop {
            // if the buf length is not long enough to continue,
            // jump out of the loop.
            if len.saturating_sub(offset) < 4 {
                break;
            }

            let start = offset;

            // get attribute type
            let key = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);

            // get attribute size
            let size = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]) as usize;

            // check if the attribute length has overflowed.
            offset += 4;
            if len.saturating_sub(offset) < size {
                break;
            }

            // body range.
            let range = offset..(offset + size);

            // if there are padding bytes,
            // skip padding size.
            if size > 0 {
                offset += size + alignment_32(size);
            }

            // Integrity does not cover what follows it, so only these may come after it
            // (RFC 8489 §14.5).
            let attrkind = AttributeType::try_from(key);
            if find_integrity
                && !matches!(
                    attrkind,
                    Ok(AttributeType::MessageIntegritySha256 | AttributeType::Fingerprint)
                )
            {
                continue;
            }

            // EVEN-PORT and RESERVATION-TOKEN are known and ignored rather than refused: coturn's
            // turnutils_uclient sends both, with an all-zero token when it got none.
            let attrkind = match attrkind {
                Ok(AttributeType::Unknown) | Err(_) => {
                    if key < 0x8000 {
                        attributes.append_unknown(key);
                    }

                    continue;
                }
                Ok(kind) => kind,
            };

            // A FINGERPRINT that does not match means this is not a STUN message (RFC 8489 §7.3).
            if attrkind == AttributeType::Fingerprint
                && (size != 4
                    || start + 8 != len
                    || bytes[range.clone()] != fingerprint(&bytes[..start]).to_be_bytes())
            {
                return Err(Error::SummaryFailed);
            }

            // check whether the current attribute is MessageIntegrity,
            // if it is, mark this attribute has been found.
            if matches!(
                attrkind,
                AttributeType::MessageIntegrity | AttributeType::MessageIntegritySha256
            ) {
                find_integrity = true;
            }

            // get attribute body
            // insert attribute to attributes list.
            attributes.append(attrkind, range);
        }

        Ok(Self {
            transaction_id,
            attributes,
            method,
            bytes,
        })
    }

    /// # Test
    ///
    /// ```
    /// use turn_server::codec::message::*;
    ///
    /// let buffer: [u8; 20] = [
    ///     0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0x72, 0x6d, 0x49, 0x42,
    ///     0x72, 0x52, 0x64, 0x48, 0x57, 0x62, 0x4b, 0x2b,
    /// ];
    ///
    /// let size = Message::message_size(&buffer[..]).unwrap();
    ///
    /// assert_eq!(size, 20);
    /// ```
    pub fn message_size(buffer: &[u8]) -> Result<usize, Error> {
        if buffer.len() < 4 || buffer[0] >> 6 != 0 {
            return Err(Error::InvalidInput);
        }

        Ok(u16::from_be_bytes(buffer[2..4].try_into()?) as usize + 20)
    }
}

/// compute padding size.
///
/// RFC5766 stipulates that the attribute content is a multiple of 4.
///
/// # Test
///
/// ```
/// use turn_server::codec::message::alignment_32;
///
/// assert_eq!(alignment_32(4), 0);
/// assert_eq!(alignment_32(0), 0);
/// assert_eq!(alignment_32(5), 3);
/// ```
#[inline(always)]
pub fn alignment_32(size: usize) -> usize {
    let range = size % 4;
    if size == 0 || range == 0 {
        return 0;
    }

    4 - range
}
