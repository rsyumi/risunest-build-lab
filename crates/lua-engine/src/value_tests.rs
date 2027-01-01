//! Values without an engine.
use super::*;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};

struct Lease(Arc<AtomicBool>);
impl Drop for Lease { fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); } }

#[derive(Debug,PartialEq)]
enum KeyPrimitive {Undefined,Null,Boolean(bool),Number(f64),Text(Vec<u16>)}

struct KeyVisitor {result:Option<KeyPrimitive>,remaining_work:usize,remaining_bytes:usize}

impl Default for KeyVisitor {
    fn default()->Self {Self {result:None,remaining_work:10_000,remaining_bytes:100_000}}
}

impl ValueVisitor for KeyVisitor {
    fn visit(&mut self,event:ValueEvent<'_>)->Result<(),String>{
        self.result=Some(match event{
            ValueEvent::Undefined=>KeyPrimitive::Undefined,ValueEvent::Null=>KeyPrimitive::Null,
            ValueEvent::Boolean(value)=>KeyPrimitive::Boolean(value),ValueEvent::Number(value)=>KeyPrimitive::Number(value),
            ValueEvent::Text(value)=>KeyPrimitive::Text(value.to_vec()),_=>return Err("expected primitive key".into()),
        });
        Ok(())
    }
}

impl PropertyKeyVisitor for KeyVisitor {
    fn checkpoint(&mut self)->Result<(),String>{
        self.remaining_work=self.remaining_work.checked_sub(1).ok_or("key work refused")?;Ok(())
    }
    fn reserve(&mut self,bytes:usize)->Result<(),String>{
        self.remaining_bytes=self.remaining_bytes.checked_sub(bytes).ok_or("key allocation refused")?;Ok(())
    }
    fn number_units(&mut self,value:f64)->Result<Vec<u16>,String>{Ok(value.to_string().encode_utf16().collect())}
}

#[test]
fn storage_key_conversion_preserves_ordinary_data_errors_and_exact_utf16() {
    let limits=ValueLimits::default();
    let scalar=|value|VariableValue::scalar(value,limits);
    let string=|value:&str|scalar(Scalar::String(value.into()));
    let array=|values|VariableValue::array(values,limits);
    let own=vec![("toString".encode_utf16().collect(),Js::Number(17.0))];
    let inherited=VariableValue::from_graph(vec![Js::Reference(0)],vec![
        Node::Object {own:Vec::new(),prototype:Prototype::Value(Js::Reference(1))},Node::Object {own:own.clone(),prototype:Prototype::Builtin},
    ],limits).unwrap().remove(0);
    let text=|value:&str|KeyPrimitive::Text(value.encode_utf16().collect());
    for (value,expected) in [
        (scalar(Scalar::Number(7.0)),Ok(KeyPrimitive::Number(7.0))),(string("7"),Ok(text("7"))),
        (scalar(Scalar::Boolean(false)),Ok(KeyPrimitive::Boolean(false))),(scalar(Scalar::Nil),Ok(KeyPrimitive::Null)),
        (VariableValue::undefined(limits),Ok(KeyPrimitive::Undefined)),
        (array(vec![scalar(Scalar::Number(7.0)),string("tail")]),Ok(text("7,tail"))),
        (array(vec![array(vec![string("one"),string("two")]),string("three")]),Ok(text("one,two,three"))),
        (VariableValue::object(Vec::new(),limits),Ok(text("[object Object]"))),
        (VariableValue::from_graph(vec![Js::Reference(0)],vec![Node::Object {own,prototype:Prototype::Builtin}],limits).unwrap().remove(0),
            Err("lua-script-error:cannot convert data key to primitive")),
        (inherited,Err("lua-script-error:cannot convert data key to primitive")),
        (VariableValue::text(vec![0xd800],limits),Ok(KeyPrimitive::Text(vec![0xd800]))),
    ] {
        for storage in [false,true]{
            let mut visitor=KeyVisitor::default();
            let result=if storage{value.visit_storage_key(&mut visitor)}else{value.visit_property_key(&mut visitor)};
            match &expected{
                Ok(expected)=>{result.unwrap();assert_eq!(visitor.result.as_ref(),Some(expected));}
                Err(expected)=>{assert_eq!(result,Err((*expected).into()));assert_eq!(visitor.result,None);}
            }
        }
    }
}

#[test]
fn storage_key_conversion_refuses_before_publishing_when_work_or_allocation_is_exhausted() {
    let value=VariableValue::array(vec![VariableValue::scalar(Scalar::String("bounded".into()),ValueLimits::default())],ValueLimits::default());
    let mut visitor=KeyVisitor {remaining_work:0,..KeyVisitor::default()};
    assert_eq!(value.visit_storage_key(&mut visitor),Err("key work refused".into()));
    assert_eq!(visitor.result,None);
    let mut visitor=KeyVisitor {remaining_bytes:0,..KeyVisitor::default()};
    assert_eq!(value.visit_storage_key(&mut visitor),Err("key allocation refused".into()));
    assert_eq!(visitor.result,None);
    let mut visitor=KeyVisitor::default();
    value.visit_storage_key(&mut visitor).unwrap();
    assert_eq!(visitor.result,Some(KeyPrimitive::Text("bounded".encode_utf16().collect())));
}

#[test]
fn raw_key_metadata_admits_utf16_comparison_work_without_coercion() {
    let text=VariableValue::scalar(Scalar::String("😀x".into()),ValueLimits::default());
    let shorter=VariableValue::scalar(Scalar::String("😀".into()),ValueLimits::default());
    let array=VariableValue::array(vec![text.clone()],ValueLimits::default());
    let number=VariableValue::scalar(Scalar::Number(7.0),ValueLimits::default());
    assert_eq!(text.text_units(),Some([0xd83d,0xde00,120].as_slice()));
    assert_eq!(array.text_units(),None);
    assert_eq!(number.text_units(),None);
    assert_eq!(text.key_comparison_work(&shorter),3);
    assert_eq!(shorter.key_comparison_work(&text),3);
    assert_eq!(text.key_comparison_work(&array),1);
    assert_eq!(array.key_comparison_work(&array.clone()),1);
    assert_eq!(number.key_comparison_work(&number),1);
    let compare=|left:&VariableValue,right:&VariableValue,remaining:&mut usize|->Result<bool,&str>{
        *remaining=remaining.checked_sub(left.key_comparison_work(right)).ok_or("key comparison work refused")?;
        Ok(left.same_value_zero(right))
    };
    assert_eq!(compare(&text,&text,&mut 3),Err("key comparison work refused"));
    let mut remaining=4;
    assert_eq!(compare(&text,&text,&mut remaining),Ok(true));
    assert_eq!(remaining,0);
    assert_eq!(compare(&text,&shorter,&mut 3),Ok(false));
    assert_eq!(compare(&array,&array.clone(),&mut 1),Ok(true));
    assert_eq!(compare(&text,&number,&mut 1),Ok(false));
}

#[test]
fn a_value_keeps_its_units_and_what_it_holds_until_its_last_copy_goes() {
    for value in [VariableValue::text(vec![0xd800],ValueLimits::default()),VariableValue::object(Vec::new(),ValueLimits::default())] {
        let released=Arc::new(AtomicBool::new(false));
        let same=match value.text_units() {
            Some(units)=>{assert_eq!(units,[0xd800]);true}
            None=>false,
        };
        let value=value.retain(Arc::new(Lease(released.clone())));
        let copy=value.clone();
        assert!(value.same_value_zero(&copy));
        assert_eq!(value.same_value_zero(&VariableValue::text(vec![0xd800],ValueLimits::default())),same);
        assert!(!value.same_value_zero(&VariableValue::text(vec![0xfffd],ValueLimits::default())));
        assert!(!value.same_value_zero(&VariableValue::object(Vec::new(),ValueLimits::default())));
        drop(value);
        assert!(!released.load(Ordering::SeqCst));
        drop(copy);
        assert!(released.load(Ordering::SeqCst));
    }
}
